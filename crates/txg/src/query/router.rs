//! Global shard routing (`router.txg` ATTR + ADMIN prominence) and query span generation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use texspace_spatial::haversine_meters;
use texspace_text::query_parse::*;
use texspace_text::{
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_international_postal_token,
    is_unambiguous_street_prefix, normalize_attribute, romanize_to_latin_variants,
    strip_directional_affix,
};

use super::cache::TxgCache;
use super::fuzzy::{
    damerau_levenshtein_bounded, early_transposition_variants, find_neighbor_str_fences,
    fuzzy_find_in_sorted_rows_weighted, fuzzy_lookup_in_attr_blocks, is_fuzzy_eligible,
};
use super::helpers::{
    first_clause_break, is_iata_query, query_mentions_airport, should_skip_long_span,
};
use super::types::*;
use crate::codec::BlockRef;
use crate::format::*;
use crate::v4::{ShardSet, extract_trigrams};

#[derive(Clone, Debug)]
pub(super) struct SpanCandidate {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) mask: u64,
    pub(super) raw_norm: String,
    /// `(lookup_norm, text_score, is_exact, is_coemit)`
    pub(super) lookups: Vec<(String, f64, bool, bool)>,
}

pub(super) type RoutedShardList = Vec<(String, Option<u32>, Vec<(f64, f64)>, u8)>;

#[derive(Clone, Copy)]
pub(super) struct RouterQuery<'a> {
    pub router_path: &'a str,
    pub router: &'a RouterRoot,
    pub tokens: &'a [String],
    pub spans: &'a [SpanCandidate],
    pub clause_break_mask: u64,
    pub focus_pt: Option<(f64, f64)>,
}

#[derive(Clone, Copy)]
struct TrigramProbeCfg {
    min_pop_ed1: u8,
    min_pop_ed2: u8,
    max_take: usize,
    base_weight: f64,
    pop_weight: f64,
    mark_prom: bool,
}

type AttrBlockMap = HashMap<u64, Arc<Vec<AttrShardRow>>>;
type AdminBlockMap = HashMap<u64, Arc<Vec<RouterAdminRow>>>;
type TopShards = Vec<(u16, u8)>;
type FuzzyAttrHit = (ShardSet, TopShards, String, usize, u64);
type ResolvedAttrHit = (ShardSet, TopShards, String, bool);

/// Per-shard routing accumulator shared across routing stages.
struct RoutingAccum {
    masks: Vec<u64>,
    weight: Vec<f64>,
    has_postal: Vec<bool>,
    postal_prom: Vec<u8>,
    has_prom: Vec<bool>,
    hint_pts: Vec<Vec<(f64, f64)>>,
    has_airport_probe: Vec<bool>,
    standalone_center_sid: Option<usize>,
}

impl RoutingAccum {
    fn new(n: usize) -> Self {
        Self {
            masks: vec![0u64; n],
            weight: vec![0.0; n],
            has_postal: vec![false; n],
            postal_prom: vec![0u8; n],
            has_prom: vec![false; n],
            hint_pts: vec![Vec::new(); n],
            has_airport_probe: vec![false; n],
            standalone_center_sid: None,
        }
    }

    fn push_hint_pt(&mut self, sid: usize, la: f64, lo: f64) {
        let hints = &mut self.hint_pts[sid];
        if hints.len() < 4
            && !hints
                .iter()
                .any(|&(pla, plo)| haversine_meters(la, lo, pla, plo) < 5_000.0)
        {
            hints.push((la, lo));
        }
    }
}

#[inline]
fn is_admin_prominence_span(sc: &SpanCandidate) -> bool {
    (1..=5).contains(&sc.len)
        && sc.raw_norm.len() >= 2
        && !sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
        && !texspace_text::is_stopword(&sc.raw_norm)
        && !sc
            .raw_norm
            .split_whitespace()
            .last()
            .is_some_and(is_bare_street_affix)
}

#[inline]
fn lookup_exact_row(
    router: &RouterRoot,
    key: &str,
    bmap: &AttrBlockMap,
) -> Option<AttrShardRow> {
    let f = router.find_attr_block(key)?;
    let rows = bmap.get(&f.block.offset)?;
    let idx = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(key)).ok()?;
    Some(rows[idx].clone())
}

#[inline]
fn lookup_exact_set(router: &RouterRoot, key: &str, bmap: &AttrBlockMap) -> Option<ShardSet> {
    lookup_exact_row(router, key, bmap).map(|r| r.shard_set)
}

fn lookup_fuzzy_attr(
    router: &RouterRoot,
    key: &str,
    bmap: &AttrBlockMap,
) -> Option<FuzzyAttrHit> {
    fuzzy_lookup_in_attr_blocks(
        &router.attr_fences,
        bmap,
        key,
        |r| r.attr_norm.as_str(),
        |r| r.shard_set.len() as u64,
    )
    .map(|(row, dist, _, w)| (row.shard_set, row.top_shards, row.attr_norm, dist, w))
}

fn push_airport_span_lookups(text: &str, push_lk: &mut impl FnMut(String, f64, bool, bool)) {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let last = *parts.last().unwrap_or(&"");
    if !is_airport_keyword(last) {
        return;
    }
    let has_qual = parts.iter().any(|&p| is_airport_qualifier(p));
    if has_qual && parts.len() >= 3 {
        let stripped: Vec<&str> = parts
            .iter()
            .copied()
            .filter(|&p| !is_airport_qualifier(p))
            .collect();
        if stripped.len() >= 2 {
            push_lk(stripped.join(" "), 0.97, true, true);
        }
    } else if last == "airport" && parts.len() >= 2 {
        let prefix = &parts[..parts.len() - 1];
        let pfx = prefix.join(" ");
        push_lk(format!("{pfx} international airport"), 0.96, true, true);
        push_lk(format!("{pfx} regional airport"), 0.95, true, false);
        if parts.len() >= 3 {
            push_lk(format!("{pfx} municipal airport"), 0.95, true, false);
            let prev = prefix[prefix.len() - 1];
            if matches!(prev, "center" | "field" | "airfield" | "airpark" | "base" | "port") {
                push_lk(pfx, 0.97, true, true);
                if prefix.len() >= 3 && prefix[prefix.len() - 2] == "air" && prev == "center" {
                    let lead = prefix[..prefix.len() - 2].join(" ");
                    push_lk(format!("{lead} international air center"), 0.96, true, true);
                }
            }
        }
    } else if matches!(last, "airfield" | "airpark" | "aerodrome") && parts.len() >= 2 {
        let pfx = parts[..parts.len() - 1].join(" ");
        push_lk(format!("{pfx} airport"), 0.95, true, false);
    }
}

pub(super) fn build_query_spans(
    tokens: &[String],
    unit_mask: u64,
    paren_mask: u64,
    clause_break_mask: u64,
) -> Vec<SpanCandidate> {
    let subseqs = enumerate_subsequences_with_paren(tokens, 8, unit_mask, paren_mask);
    let iata_q = is_iata_query(tokens);
    let first_comma_tok = first_clause_break(clause_break_mask);
    let mut out = Vec::with_capacity(subseqs.len());

    for sub in subseqs {
        if sub.text.len() < 2
            || is_clause_breaking_street_span(tokens, sub.start, sub.len, clause_break_mask)
        {
            continue;
        }
        let mut lookups: Vec<(String, f64, bool, bool)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_lk = |norm: String, score: f64, exact: bool, coemit: bool| {
            if norm.len() >= 2 && seen.insert(norm.clone()) {
                lookups.push((norm, score, exact, coemit));
            }
        };

        // 1a. 3-letter ASCII IATA airport code priority (`"lhr"` / `"bio airport"`).
        if iata_q
            && sub.len == 1
            && sub.start == 0
            && (query_mentions_airport(tokens)
                || expand_metro_and_territory_code(&sub.text).is_empty())
        {
            push_lk(format!("{} airport", sub.text), 1.0, true, true);
        }

        // 1a2. Spaced Canadian/Dutch fine unit postcodes (`"h3b 2y5"` -> `"h3b2y5"`).
        if sub.len == 2 {
            if let Some(glued) = spaced_fine_postcode_glued(&sub.text) {
                push_lk(glued, 1.0, true, true);
            }
        }

        // 1b. Verbatim exact subsequence.
        push_lk(sub.text.clone(), 1.0, true, false);

        let no_digits_or_street = !sub.text.bytes().any(|b| b.is_ascii_digit())
            && !attr_has_street_suffix(&sub.text);

        // 1c. Leading-clause commercial venue & definite-article normalizations (comma queries).
        if sub.start == 0 && (2..=4).contains(&sub.len) && clause_break_mask != 0 && no_digits_or_street
        {
            if !sub.text.starts_with("the ") {
                push_lk(format!("the {}", sub.text), 0.98, true, true);
            }
            let has_leading_article = ["the ", "l ", "le ", "la ", "les ", "el "]
                .iter()
                .any(|a| sub.text.starts_with(a));
            if sub.len == first_comma_tok && !has_leading_article {
                for art in ["le", "la", "les", "el"] {
                    push_lk(format!("{art} {}", sub.text), 0.98, true, false);
                }
            }
            if let Some((prefix, last)) = sub.text.rsplit_once(' ') {
                if prefix.len() >= 3
                    && matches!(
                        last,
                        "store" | "shop" | "pharmacy" | "market" | "supermarket" | "grocery"
                            | "restaurant" | "cafe" | "coffee" | "bakery" | "bar" | "grill"
                            | "deli" | "delicatessen" | "hotel" | "bank" | "branch" | "outlet"
                    )
                {
                    push_lk(prefix.to_string(), 0.96, true, true);
                }
            }
        }

        // 1d. Join consecutive leading single-letter initials (`"O.R. Tambo ..."` -> `"or tambo ..."`).
        if sub.len >= 3 && no_digits_or_street {
            let parts: Vec<&str> = sub.text.split_whitespace().collect();
            let lead_singles = parts
                .iter()
                .take_while(|p| p.len() == 1 && p.as_bytes()[0].is_ascii_alphabetic())
                .count();
            if (2..=4).contains(&lead_singles) && lead_singles < parts.len() {
                let mut joined = String::with_capacity(sub.text.len());
                for p in &parts[..lead_singles] {
                    joined.push_str(p);
                }
                for p in &parts[lead_singles..] {
                    joined.push(' ');
                    joined.push_str(p);
                }
                push_lk(joined, 0.99, true, true);
            }
        }

        // 1e. Airport qualifier canonicalization.
        if sub.len >= 2 && no_digits_or_street {
            push_airport_span_lookups(&sub.text, &mut push_lk);
        }

        // 1f. Metro & territory code co-emission (`"nyc"` -> `"new york city"`, `"sf"` -> `"san francisco"`):
        // emit on standalone 1-token queries, on trailing/post-comma non-lexical initialisms (`"..., NYC 10118"`),
        // or on a sole standalone post-comma metro code (`"..., CHI"`), never on words inside multi-word names
        // (`"São"` in `", São Paulo"` or `"par"` mid-phrase).
        if sub.len == 1 {
            let allow_metro_coemit = tokens.len() == 1
                || (is_non_prefix_metro_code(&sub.text)
                    && (sub.start + 1 == tokens.len()
                        || (clause_break_mask != 0 && sub.start >= first_comma_tok)))
                || (clause_break_mask != 0
                    && sub.start == first_comma_tok
                    && sub.start + 1 == tokens.len());
            if allow_metro_coemit {
                for &exp in expand_metro_and_territory_code(&sub.text) {
                    push_lk(exp.to_string(), 1.0, true, true);
                }
            }
        }

        // 2. Lean pure-TEXSPACE input normalizations.
        for (norm, score, exact, coemit) in txg_query_span_normalizations(&sub) {
            push_lk(norm, score, exact, coemit);
        }

        // 3. Fuzzy street-suffix canonicalization (`"fell streat"` -> `"fell st"`).
        if let Some(fixed) = fuzzy_canonicalize_suffix_subseq(&sub.text) {
            push_lk(fixed, 0.94, false, false);
        }

        // 4. Stripped directional prefix fallback (`"n mission st"` -> `"mission st"`).
        if let Some(stripped) = strip_directional_affix(&sub.text) {
            push_lk(stripped, 0.92, false, false);
        }

        // 5. Non-Latin romanization variants (fallback only when native script didn't match,
        // and require >= 4 chars on single tokens to avoid 3-char abjad consonant collisions).
        if !sub.text.is_ascii() {
            for rom in romanize_to_latin_variants(&sub.text) {
                let rn = normalize_attribute(&rom);
                if sub.len >= 2 || rn.len() >= 4 {
                    push_lk(rn, 0.93, false, false);
                }
            }
        }

        out.push(SpanCandidate {
            start: sub.start,
            len: sub.len,
            mask: sub.mask,
            raw_norm: sub.text,
            lookups,
        });
    }

    // Reversed `<POI>, <City>` exact co-emit (`"City Hall, San Francisco"` -> `"san francisco city hall"`).
    let n_breaks = clause_break_mask.count_ones();
    if (n_breaks == 1 || n_breaks == 2)
        && (3..=8).contains(&tokens.len())
        && unit_mask == 0
        && paren_mask == 0
        && !tokens
            .iter()
            .any(|t| t.bytes().any(|b| b.is_ascii_digit()) || is_bare_street_affix(t))
    {
        let split1 = first_comma_tok;
        let rem_mask = clause_break_mask & !(1u64 << (split1 - 1));
        let split2 = if n_breaks == 2 && rem_mask != 0 {
            (rem_mask.trailing_zeros() as usize) + 1
        } else {
            tokens.len()
        };
        if split1 >= 1 && split2 > split1 && split2 <= tokens.len() && split2 <= 6 {
            let rev = format!(
                "{} {}",
                tokens[split1..split2].join(" "),
                tokens[..split1].join(" ")
            );
            if rev.len() >= 6 && !out.iter().any(|s| s.raw_norm == rev) {
                out.push(SpanCandidate {
                    start: 0,
                    len: split2,
                    mask: (1u64 << split2) - 1,
                    raw_norm: rev.clone(),
                    lookups: vec![(rev, 0.99, true, true)],
                });
            }
        }
    }
    out
}

/// TXR4 Boot-Resident 0-RTT Fast Path using `postal_prefixes` + `top_admins` already inside `RouterRoot`.
fn try_boot_fast_path(
    router: &RouterRoot,
    tokens: &[String],
    spans: &[SpanCandidate],
    focus_pt: Option<(f64, f64)>,
) -> Option<RoutedShardList> {
    if router.top_admins.is_empty() && router.postal_prefixes.is_empty() {
        return None;
    }

    // Case A: Unambiguous 3-char postal prefix + agreeing prominent boot admin -> 0 extra router RTTs!
    let mut postal_sids: Option<Vec<u16>> = None;
    for sc in spans.iter().rev() {
        if sc.len != 1 {
            continue;
        }
        let s = sc.raw_norm.as_str();
        let is_5digit = s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit());
        if is_5digit && sc.start == 0 && tokens.len() > 2 {
            continue;
        }
        if is_5digit
            && tokens.get(sc.start + 1).is_some_and(|nxt| {
                (3..=4).contains(&nxt.len()) && nxt.bytes().all(|b| b.is_ascii_digit())
            })
        {
            continue;
        }
        let is_pc =
            is_5digit || ((5..=7).contains(&s.len()) && is_international_postal_token(s));
        if is_pc && s.len() >= 3 {
            if let Some(sids) = router.find_postal_prefix(&s[..3]) {
                postal_sids = Some(sids.to_vec());
                break;
            }
        }
    }
    if let Some(psids) = postal_sids {
        let mut agreed: Vec<u16> = Vec::new();
        let mut has_strong_admin_agree = false;
        let mut boot_span_hits: Vec<&[RouterAdminRow]> = Vec::new();
        for sc in spans {
            if sc.len <= 3 && is_admin_prominence_span(sc) {
                let rows = router.find_boot_admins(&sc.raw_norm);
                if !rows.is_empty() {
                    for row in rows {
                        if psids.contains(&row.shard_idx) {
                            if row.layer <= 3 && row.pop_q8 >= 175 {
                                has_strong_admin_agree = true;
                            }
                            if !agreed.contains(&row.shard_idx) {
                                agreed.push(row.shard_idx);
                            }
                        }
                    }
                    boot_span_hits.push(rows);
                }
            }
        }
        let has_contradiction = boot_span_hits.iter().any(|rows| {
            let is_prominent = rows
                .iter()
                .any(|r| r.layer <= 1 || (r.layer <= 3 && r.pop_q8 >= 185));
            is_prominent && !rows.iter().any(|r| agreed.contains(&r.shard_idx))
        });
        if has_strong_admin_agree && !agreed.is_empty() && agreed.len() <= 2 && !has_contradiction {
            let mut out: RoutedShardList = agreed
                .into_iter()
                .filter_map(|sid| router.shards.get(sid as usize))
                .map(|s| (s.rel_path.clone(), Some(s.shard_root_end), Vec::new(), 0))
                .collect();
            if let Some((la, lo)) = focus_pt {
                if let Some(s) = pick_shard_for_point(&router.shards, la, lo) {
                    if !out.iter().any(|(p, _, _, _)| p == &s.rel_path) && out.len() < 2 {
                        if let Some(fidx) =
                            router.shards.iter().position(|x| x.rel_path == s.rel_path)
                        {
                            if psids.contains(&(fidx as u16)) {
                                out.push((s.rel_path.clone(), Some(s.shard_root_end), Vec::new(), 0));
                            }
                        }
                    }
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }

    // Case B: Standalone major country/region/city (`"France"`, `"Paris"`, `"London"`).
    // For 3-letter ASCII IATA queries (`"lhr"`, `"sfo"`), only fast-path exact ISO-3 countries
    // (`layer == 0`, e.g. `"fra"` -> France) so non-Latin consonantal transliterations (e.g.
    // `"lhr"` -> Lahore) never shadow canonical IATA airports before `"{code} airport"` routing.
    if tokens.len() <= 3 {
        let full_sc = spans
            .iter()
            .find(|sc| sc.len == tokens.len() && is_admin_prominence_span(sc))?;
        let hits = router.find_boot_admins(&full_sc.raw_norm);
        let best = hits.first()?;
        let min_pop = if focus_pt.is_none() { 200 } else { 225 };
        if best.pop_q8 < min_pop || best.layer > 3 {
            return None;
        }
        if is_iata_query(tokens) && best.layer != LAYER_COUNTRY {
            return None;
        }
        let mut cands: Vec<u16> = Vec::new();
        let mut cand_pts: Vec<(f64, f64)> = Vec::new();
        if let Some(cs) = pick_shard_for_point(&router.shards, best.lat, best.lon) {
            if let Some(ci) = router.shards.iter().position(|x| x.rel_path == cs.rel_path) {
                if hits.iter().any(|h| h.shard_idx == ci as u16) {
                    cands.push(ci as u16);
                    cand_pts.push((best.lat, best.lon));
                }
            }
        }
        for h in hits {
            if h.pop_q8.saturating_add(12) >= best.pop_q8 && !cands.contains(&h.shard_idx) {
                let dup_border = cand_pts
                    .iter()
                    .any(|&(la, lo)| haversine_meters(h.lat, h.lon, la, lo) < 150_000.0);
                if !dup_border {
                    cands.push(h.shard_idx);
                    cand_pts.push((h.lat, h.lon));
                    if cands.len() >= 2 {
                        break;
                    }
                }
            }
        }
        if let Some((fla, flo)) = focus_pt {
            for h in hits {
                if !cands.contains(&h.shard_idx)
                    && haversine_meters(h.lat, h.lon, fla, flo) <= 250_000.0
                {
                    cands.push(h.shard_idx);
                    break;
                }
            }
            let focus_covered = best.layer == 0
                || pick_shard_for_point(&router.shards, fla, flo).is_some_and(|fs| {
                    router
                        .shards
                        .iter()
                        .position(|x| x.rel_path == fs.rel_path)
                        .is_some_and(|fi| cands.contains(&(fi as u16)))
                });
            if !focus_covered {
                cands.clear();
            }
        }
        if !cands.is_empty() {
            let out = cands
                .into_iter()
                .filter_map(|sid| {
                    let s = router.shards.get(sid as usize)?;
                    let pts: Vec<(f64, f64)> = hits
                        .iter()
                        .filter(|h| h.shard_idx == sid && h.pop_q8 >= 175 && h.layer <= 5)
                        .take(2)
                        .map(|h| (h.lat, h.lon))
                        .collect();
                    Some((s.rel_path.clone(), Some(s.shard_root_end), pts, 0))
                })
                .collect();
            return Some(out);
        }
    }
    None
}

fn collect_airport_probes(
    router: &RouterRoot,
    tokens: &[String],
    clause_break_mask: u64,
    airport_tok_mask: u64,
    block_map: &AttrBlockMap,
    trans_needed: &mut Vec<BlockRef>,
) -> Vec<(String, u64, bool)> {
    let mut airport_probes: Vec<(String, u64, bool)> = Vec::new();
    let mut seen_probes: HashSet<String> = HashSet::new();
    let mut add_probe = |key: String, mask: u64, is_post_comma: bool| {
        if seen_probes.insert(key.clone()) {
            if let Some(f) = router.find_attr_block(&key) {
                if !block_map.contains_key(&f.block.offset) && !trans_needed.contains(&f.block) {
                    trans_needed.push(f.block);
                }
            }
            airport_probes.push((key, mask, is_post_comma));
        }
    };
    let first_comma = if clause_break_mask != 0 {
        first_clause_break(clause_break_mask)
    } else {
        tokens.len()
    };
    if first_comma < tokens.len() {
        let rem_mask = clause_break_mask & !(1u64 << (first_comma - 1));
        let second_comma = if rem_mask != 0 {
            (rem_mask.trailing_zeros() as usize) + 1
        } else {
            tokens.len()
        };
        let city_end = second_comma.min(first_comma + 3).min(tokens.len());
        if city_end > first_comma {
            let city = tokens[first_comma..city_end].join(" ");
            let mut cmask = airport_tok_mask;
            for i in first_comma..city_end {
                if i < 64 {
                    cmask |= 1u64 << i;
                }
            }
            for suf in [
                "airport",
                "international airport",
                "regional airport",
                "municipal airport",
            ] {
                add_probe(format!("{city} {suf}"), cmask, true);
            }
        }
    }
    let pre_end = first_comma.min(tokens.len());
    let core: Vec<(usize, &str)> = tokens[..pre_end]
        .iter()
        .enumerate()
        .filter(|&(_, t)| {
            t.chars().count() >= 3
                && !texspace_text::is_stopword(t)
                && !is_airport_keyword(t)
                && !is_airport_qualifier(t)
                && !matches!(t.as_str(), "air" | "field" | "base" | "center" | "centre")
        })
        .map(|(i, t)| (i, t.as_str()))
        .collect();
    if let Some(&(i0, w0)) = core.first() {
        let m0 = airport_tok_mask | if i0 < 64 { 1u64 << i0 } else { 0 };
        add_probe(format!("{w0} airport"), m0, false);
        add_probe(format!("{w0} international airport"), m0, false);
        add_probe(format!("{w0} regional airport"), m0, false);
    }
    if core.len() >= 2 {
        let (i0, w0) = core[0];
        let (i1, w1) = core[1];
        let m01 = airport_tok_mask
            | if i0 < 64 { 1u64 << i0 } else { 0 }
            | if i1 < 64 { 1u64 << i1 } else { 0 };
        add_probe(format!("{w0} {w1} airport"), m01, false);
        add_probe(format!("{w0} {w1} international airport"), m01, false);
        let &(il, wl) = core.last().unwrap();
        if wl != w0 {
            let ml = airport_tok_mask | if il < 64 { 1u64 << il } else { 0 };
            add_probe(format!("{wl} airport"), ml, false);
            add_probe(format!("{wl} international airport"), ml, false);
        }
    }
    airport_probes
}

#[inline]
fn admin_block_exact_slice<'a>(rows: &'a [RouterAdminRow], key: &str) -> &'a [RouterAdminRow] {
    let start = rows.partition_point(|r| r.name_norm.as_str() < key);
    let end = rows[start..]
        .partition_point(|r| r.name_norm.as_str() == key)
        + start;
    &rows[start..end]
}

#[inline]
fn max_exact_admin_pop(
    router: &RouterRoot,
    key: &str,
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
) -> u8 {
    let boot_pop = router
        .find_boot_admins(key)
        .iter()
        .map(|r| r.pop_q8)
        .max()
        .unwrap_or(0);
    let inline_pop = lookup_exact_row(router, key, block_map)
        .and_then(|r| r.top_shards.first().map(|&(_, p)| p))
        .unwrap_or(0);
    let blk_pop = admin_block_map
        .values()
        .flat_map(|rows| admin_block_exact_slice(rows, key).iter())
        .map(|r| r.pop_q8)
        .max()
        .unwrap_or(0);
    boot_pop.max(inline_pop).max(blk_pop)
}

#[inline]
fn max_exact_span_admin_pop(
    router: &RouterRoot,
    sc: &SpanCandidate,
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
) -> u8 {
    let mut best = max_exact_admin_pop(router, &sc.raw_norm, block_map, admin_block_map);
    for (lk, _, is_exact, _) in &sc.lookups {
        if *is_exact && lk != &sc.raw_norm && lookup_exact_row(router, lk, block_map).is_some() {
            best = best.max(max_exact_admin_pop(router, lk, block_map, admin_block_map));
        }
    }
    best
}

/// Binary-search the contiguous slice of boot-resident `top_admins` sharing `key`'s first char
/// (`O(log N)`, zero allocations, 0 RTTs).
fn boot_admin_prefix_slice<'a>(
    top_admins: &'a [RouterAdminRow],
    key: &str,
) -> &'a [RouterAdminRow] {
    let Some(first_ch) = key.chars().next() else {
        return &[];
    };
    let start = top_admins.partition_point(|r| r.name_norm.chars().next() < Some(first_ch));
    let end = top_admins[start..]
        .partition_point(|r| r.name_norm.starts_with(first_ch))
        + start;
    &top_admins[start..end]
}

/// Whether `sc` sits cleanly in a post-comma locality clause (without crossing an interior comma)
/// or forms the trailing locality span of a comma-free multi-token street address (`tokens.len() > 3`).
fn is_trailing_or_post_comma_span(
    tokens: &[String],
    clause_break_mask: u64,
    sc: &SpanCandidate,
) -> bool {
    if sc.start == 0
        || sc
            .raw_norm
            .split_whitespace()
            .any(is_airport_keyword)
    {
        return false;
    }
    if clause_break_mask != 0 {
        let first_comma = first_clause_break(clause_break_mask);
        if sc.start < first_comma {
            return false;
        }
        let end_bit = if sc.start + sc.len <= 64 {
            1u64 << (sc.start + sc.len - 1)
        } else {
            0
        };
        let interior_mask = sc.mask & !end_bit;
        (interior_mask & clause_break_mask) == 0
    } else {
        sc.start + sc.len == tokens.len()
            && tokens[..sc.start].iter().any(|t| {
                is_bare_street_affix(t) || t.bytes().any(|b| b.is_ascii_digit())
            })
    }
}

/// Whether `sc` is an obscure post-comma / trailing locality span (comma-separated query of any
/// length, or comma-free multi-token street address with `tokens.len() > 3`) whose exact `ATTR`
/// hit only spans a handful of shards (`<= 6`) with low admin prominence (`< 175`) and NO narrow
/// (`<= 2`-shard) corroborating post-comma admin/postcode in the same shard, or missed `ATTR` as
/// a multi-word phrase even though its individual tokens matched separately.
fn is_obscure_post_comma_admin(
    rq: &RouterQuery<'_>,
    sc: &SpanCandidate,
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
) -> (bool, u8) {
    if (rq.tokens.len() <= 3 && rq.clause_break_mask == 0)
        || sc.len > 2
        || sc.raw_norm.chars().count() < 5
        || should_skip_attr_span(rq.tokens, sc.start, sc.len, &sc.raw_norm)
        || !is_admin_prominence_span(sc)
        || !is_fuzzy_eligible(&sc.raw_norm)
        || !is_trailing_or_post_comma_span(rq.tokens, rq.clause_break_mask, sc)
    {
        return (false, 0);
    }
    match sc
        .lookups
        .iter()
        .find_map(|(lk, _, _, _)| lookup_exact_row(rq.router, lk, block_map).map(|r| (lk.as_str(), r)))
    {
        None => (sc.len == 2, 0),
        Some((_lk, row)) => {
            if row.shard_set.len() > 6 {
                return (false, 255);
            }
            let exact_pop = max_exact_span_admin_pop(rq.router, sc, block_map, admin_block_map);
            if exact_pop >= 175 {
                return (false, exact_pop);
            }
            // Only a narrow (`<= 2`-shard) disjoint post-comma admin/postcode anchor sharing one
            // of `row`'s shards truly corroborates the shard (e.g. `"..., Redfern, Sydney"` or
            // `"..., Castelginest, 31780"`). Broad multi-shard countries (`"USA"`) or noisy
            // 2-letter codes (`"CA"`) span many shards and can accidentally overlap an obscure
            // typo POI in the wrong shard (e.g. `"San Fransisco Airport"` in `us_wa`).
            let first_comma = first_clause_break(rq.clause_break_mask);
            let corroborated_by_admin = rq.clause_break_mask != 0
                && rq.spans.iter().any(|other| {
                    other.start >= first_comma
                        && (other.mask & sc.mask) == 0
                        && other.len <= 2
                        && other.lookups.iter().any(|(olk, _, _, _)| {
                            let Some(orow) = lookup_exact_row(rq.router, olk, block_map) else {
                                return false;
                            };
                            if orow.shard_set.len() > 2 {
                                return false;
                            }
                            let is_anchor = is_international_postal_token(&other.raw_norm)
                                || (other.raw_norm.len() == 2
                                    && other.raw_norm.bytes().all(|b| b.is_ascii_alphabetic()))
                                || max_exact_admin_pop(
                                    rq.router,
                                    olk,
                                    block_map,
                                    admin_block_map,
                                ) >= 175;
                            is_anchor
                                && row.shard_set.iter().any(|sid| orow.shard_set.contains(sid))
                        })
                });
            // Only a unique 1-shard exact street phrase overlapping `row`'s shard pins the target
            // shard unambiguously without risking multi-shard typo-POI collisions.
            let corroborated_by_rare_street = rq.router.shards.len() >= 16
                && rq.spans.iter().any(|other| {
                    (other.mask & sc.mask) == 0
                        && other.len >= 2
                        && attr_has_street_suffix(&other.raw_norm)
                        && other.lookups.iter().any(|(olk, _, _, _)| {
                            lookup_exact_row(rq.router, olk, block_map).is_some_and(|orow| {
                                orow.shard_set.len() == 1
                                    && row.shard_set.iter().any(|sid| orow.shard_set.contains(sid))
                            })
                        })
                });
            let corroborated = corroborated_by_admin || corroborated_by_rare_street;
            (!corroborated, exact_pop)
        }
    }
}

fn prefetch_fuzzy_router_blocks(
    rq: &RouterQuery<'_>,
    exact_covered_mask: u64,
    airport_needed: Vec<BlockRef>,
    block_map: &mut AttrBlockMap,
    admin_block_map: &mut AdminBlockMap,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<bool> {
    let RouterQuery {
        router_path,
        router,
        tokens,
        spans,
        ..
    } = *rq;
    let mut trans_needed = airport_needed;
    let mut trans_admin_needed: Vec<BlockRef> = Vec::new();
    let push_attr = |b: BlockRef, bmap: &AttrBlockMap, out: &mut Vec<BlockRef>| {
        if !bmap.contains_key(&b.offset) && !out.contains(&b) {
            out.push(b);
        }
    };
    let push_admin = |b: BlockRef, amap: &AdminBlockMap, out: &mut Vec<BlockRef>| {
        if !amap.contains_key(&b.offset) && !out.contains(&b) {
            out.push(b);
        }
    };

    for sc in spans {
        if sc.len > 2
            || should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
            || !is_fuzzy_eligible(&sc.raw_norm)
        {
            continue;
        }
        let exact_mask = sc
            .lookups
            .iter()
            .find_map(|(lk, _, _, _)| lookup_exact_set(router, lk, block_map));
        let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
        let exact_max_admin_pop: u8 = if sc.len == tokens.len() && is_admin_prominence_span(sc) {
            max_exact_span_admin_pop(router, sc, block_map, admin_block_map)
        } else {
            255
        };
        let obscure_standalone = rq.clause_break_mask == 0
            && sc.len == tokens.len()
            && exact_mask.is_some()
            && exact_max_admin_pop < 175;
        let (obscure_post_comma, _) = if !obscure_standalone && !(exact_mask.is_none() && has_uncovered_tok) {
            is_obscure_post_comma_admin(rq, sc, block_map, admin_block_map)
        } else {
            (false, 0)
        };
        if (exact_mask.is_none() && has_uncovered_tok) || obscure_standalone {
            for nf in find_neighbor_str_fences(&router.attr_fences, &sc.raw_norm) {
                push_attr(nf.block, block_map, &mut trans_needed);
            }
            if is_admin_prominence_span(sc) {
                if exact_mask.is_none() || sc.raw_norm.len() >= 9 {
                    for hf in find_neighbor_str_fences(&router.hot_place_fences, &sc.raw_norm) {
                        push_admin(hf.block, admin_block_map, &mut trans_admin_needed);
                    }
                    if let Some(hf) = find_str_fence(&router.hot_place_fences, &sc.raw_norm) {
                        push_admin(hf.block, admin_block_map, &mut trans_admin_needed);
                    }
                }
                for af in find_neighbor_str_fences(&router.admin_fences, &sc.raw_norm) {
                    push_admin(af.block, admin_block_map, &mut trans_admin_needed);
                }
                if let Some(af) = find_str_fence(&router.admin_fences, &sc.raw_norm) {
                    push_admin(af.block, admin_block_map, &mut trans_admin_needed);
                }
                if sc.len == tokens.len() && sc.raw_norm.chars().count() >= 5 {
                    let pref3: String = sc.raw_norm.chars().take(3).collect();
                    let pos = router
                        .admin_fences
                        .partition_point(|f| f.first_key.as_str() <= sc.raw_norm.as_str());
                    let cur = pos.saturating_sub(1);
                    let start = cur.saturating_sub(4);
                    for af in
                        &router.admin_fences[start..=cur.min(router.admin_fences.len().saturating_sub(1))]
                    {
                        if af.first_key.starts_with(&pref3) {
                            push_admin(af.block, admin_block_map, &mut trans_admin_needed);
                        }
                    }
                }
            }
            if (exact_mask.is_none() || obscure_standalone)
                && lookup_fuzzy_attr(router, &sc.raw_norm, block_map).is_none()
            {
                for tv in early_transposition_variants(&sc.raw_norm) {
                    if let Some(f) = router.find_attr_block(&tv) {
                        push_attr(f.block, block_map, &mut trans_needed);
                    }
                    if is_admin_prominence_span(sc) {
                        for af in router.find_admin_prefix_blocks(&tv, 2) {
                            push_admin(af.block, admin_block_map, &mut trans_admin_needed);
                        }
                    }
                }
            }
        } else if obscure_post_comma {
            // Fetch only the compact `hot_place_fences` block (and immediate ±1 neighbor) so
            // obscure exact OSM typo POIs (`"San Fransisco"`, `"San Fracisco"`, `"Seatle"`) can
            // rescue onto major cities without touching full `attr_fences` or `admin_fences`.
            if let Some(hf) = find_str_fence(&router.hot_place_fences, &sc.raw_norm) {
                push_admin(hf.block, admin_block_map, &mut trans_admin_needed);
            }
            for hf in find_neighbor_str_fences(&router.hot_place_fences, &sc.raw_norm)
                .into_iter()
                .take(2)
            {
                push_admin(hf.block, admin_block_map, &mut trans_admin_needed);
            }
            if exact_mask.is_none() {
                for tv in early_transposition_variants(&sc.raw_norm) {
                    if let Some(hf) = find_str_fence(&router.hot_place_fences, &tv) {
                        push_admin(hf.block, admin_block_map, &mut trans_admin_needed);
                    }
                }
            }
        }
    }
    for bref in trans_needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    for bref in trans_admin_needed {
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, bref, missing)?
        {
            admin_block_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(false);
    }

    // Ensure `ADMIN` prominence blocks exist for any fuzzy-resolved admin span.
    for sc in spans {
        if !is_admin_prominence_span(sc)
            || sc.len > 3
            || should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
            || !is_fuzzy_eligible(&sc.raw_norm)
        {
            continue;
        }
        let exact_mask = sc
            .lookups
            .iter()
            .find_map(|(lk, _, _, _)| lookup_exact_set(router, lk, block_map));
        let need_fuzzy_admin = (exact_mask.is_none() && (sc.mask & !exact_covered_mask) != 0)
            || (sc.len == tokens.len() && exact_mask.as_ref().is_some_and(|m| m.len() <= 2));
        if need_fuzzy_admin {
            if let Some((_, _, fmk, _, _)) = lookup_fuzzy_attr(router, &sc.raw_norm, block_map) {
                for af in router.find_admin_prefix_blocks(&fmk, 2) {
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        admin_block_map.entry(af.block.offset)
                    {
                        if let Some(rows) = cache.get_router_admin_block(
                            router_path,
                            router.compression,
                            af.block,
                            missing,
                        )? {
                            e.insert(rows);
                        }
                    }
                }
            }
        }
    }
    Ok(missing.is_empty())
}

fn collect_admin_tiebreak_rows(
    router: &RouterRoot,
    admin_block_map: &AdminBlockMap,
    matched_key: &str,
    ss: &ShardSet,
    inline_top_shards: &[(u16, u8)],
    best_by_shard: &mut BTreeMap<usize, (u8, u8, Option<(f64, f64)>)>,
) {
    let n = router.shards.len();
    let mut upsert = |r: &RouterAdminRow| {
        let sid = r.shard_idx as usize;
        if sid < n && ss.contains(r.shard_idx) {
            best_by_shard
                .entry(sid)
                .and_modify(|e| {
                    if r.pop_q8 > e.0 || (r.pop_q8 == e.0 && r.layer < e.1) {
                        *e = (r.pop_q8, r.layer, Some((r.lat, r.lon)));
                    }
                })
                .or_insert((r.pop_q8, r.layer, Some((r.lat, r.lon))));
        }
    };
    for r in router.find_boot_admins(matched_key) {
        upsert(r);
    }
    for f in router.find_admin_prefix_blocks(matched_key, 2) {
        if let Some(rows) = admin_block_map.get(&f.block.offset) {
            for r in rows.iter().filter(|r| r.name_norm == matched_key) {
                upsert(r);
            }
        }
    }
    for &(sid_u16, pop_u8) in inline_top_shards {
        let sid = sid_u16 as usize;
        if sid < n && ss.contains(sid_u16) {
            best_by_shard
                .entry(sid)
                .and_modify(|e| e.0 = e.0.max(pop_u8))
                .or_insert((pop_u8, 3, None));
        }
    }
}

fn apply_admin_tiebreak_from_map(
    router: &RouterRoot,
    best_by_shard: BTreeMap<usize, (u8, u8, Option<(f64, f64)>)>,
    is_standalone_span: bool,
    shard_cnt: f64,
    subspan_factor: f64,
    accum: &mut RoutingAccum,
) {
    if best_by_shard.is_empty() {
        return;
    }
    type BestShardMeta = (u8, u8, Option<(f64, f64)>);
    let mut top: Vec<(usize, BestShardMeta)> = best_by_shard
        .iter()
        .map(|(&sid, &meta)| (sid, meta))
        .collect();
    top.sort_by(|a, b| {
        b.1.0
            .cmp(&a.1.0)
            .then_with(|| a.1.1.cmp(&b.1.1))
            .then_with(|| a.0.cmp(&b.0))
    });
    let total_admin_shards = top.len();
    let (top_pop, top_layer, top_pt) = top[0].1;
    let center_sid = top_pt.and_then(|(tla, tlo)| {
        let eligible = (is_standalone_span && (top_layer <= 3 || top_layer == 8 || top_layer == 10))
            || (!is_standalone_span && top_pop >= 190 && top_layer <= 3 && total_admin_shards <= 8);
        if eligible {
            pick_shard_for_point(&router.shards, tla, tlo)
                .and_then(|s| router.shards.iter().position(|x| x.rel_path == s.rel_path))
        } else {
            None
        }
    });
    top.truncate(6);
    let low_pop = top.last().map(|t| t.1.0).unwrap_or(0);
    let uniform_country_tie = !is_standalone_span
        && total_admin_shards > 8
        && top_pop <= low_pop.saturating_add(6);
    let has_contrast = is_standalone_span
        || (!uniform_country_tie
            && (shard_cnt <= 6.0
                || top_pop > low_pop.saturating_add(6)
                || total_admin_shards < shard_cnt as usize));
    if !has_contrast {
        return;
    }
    for (sid, (pop_u8, layer, pt)) in top {
        if let Some((la, lo)) = pt {
            if pop_u8 >= 170 && matches!(layer, 3..=5) {
                accum.push_hint_pt(sid, la, lo);
            }
        }
        let p = (pop_u8 as f64) / 255.0;
        let layer_mult = if layer <= 3 {
            if is_standalone_span { 1.4 } else { 1.15 }
        } else if matches!(layer, 4 | 5 | 8 | 10) && (is_standalone_span || pop_u8 >= 150) {
            0.90
        } else {
            0.45
        };
        accum.weight[sid] += p * p * 2.20 * layer_mult * subspan_factor;
        if pop_u8 >= 155 {
            accum.has_prom[sid] = true;
        }
    }
    if let Some(csid) = center_sid {
        if best_by_shard.contains_key(&csid) {
            accum.weight[csid] += 0.85;
            if is_standalone_span && top_pop >= 190 && top_layer <= 3 {
                accum.standalone_center_sid = Some(csid);
            }
        }
    }
}

/// Collect the best `RouterAdminRow` per distinct shard matching `name` with `pop_q8 >= min_pop`,
/// consulting both 0-RTT `top_admins` and loaded `admin_block_map` blocks and prioritizing
/// `layer <= LAYER_LOCALITY` so a prominent landmark/island alias never starves a major city.
fn collect_admin_shards_for_name(
    router: &RouterRoot,
    admin_block_map: &AdminBlockMap,
    name: &str,
    min_pop: u8,
) -> Vec<RouterAdminRow> {
    let n = router.shards.len();
    let mut per_shard: HashMap<usize, RouterAdminRow> = HashMap::new();
    let mut record = |r: &RouterAdminRow| {
        if r.name_norm != name || r.pop_q8 < min_pop {
            return;
        }
        let sid = r.shard_idx as usize;
        if sid >= n {
            return;
        }
        per_shard
            .entry(sid)
            .and_modify(|e| {
                let better_layer = r.layer <= LAYER_LOCALITY && e.layer > LAYER_LOCALITY;
                let same_tier = (r.layer <= LAYER_LOCALITY) == (e.layer <= LAYER_LOCALITY);
                if better_layer
                    || (same_tier && (r.pop_q8 > e.pop_q8 || (r.pop_q8 == e.pop_q8 && r.layer < e.layer)))
                {
                    *e = r.clone();
                }
            })
            .or_insert_with(|| r.clone());
    };
    for r in router.find_boot_admins(name) {
        record(r);
    }
    for rows in admin_block_map.values() {
        for r in rows.iter() {
            record(r);
        }
    }
    let mut out: Vec<RouterAdminRow> = per_shard.into_values().collect();
    out.sort_by(|a, b| {
        (b.layer <= LAYER_LOCALITY)
            .cmp(&(a.layer <= LAYER_LOCALITY))
            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
            .then_with(|| a.layer.cmp(&b.layer))
            .then_with(|| a.shard_idx.cmp(&b.shard_idx))
    });
    out
}

fn rescue_admin_typos(
    rq: &RouterQuery<'_>,
    exact_covered_mask: u64,
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
    accum: &mut RoutingAccum,
) -> u64 {
    let RouterQuery {
        router,
        tokens,
        spans,
        ..
    } = *rq;
    let admin_weight = |r: &RouterAdminRow| -> u64 {
        (r.pop_q8 as u64) + if r.layer <= LAYER_LOCALITY { 32 } else { 0 }
    };
    let mut rescued_mask = 0u64;
    if tokens.len() <= 3 && rq.clause_break_mask == 0 {
        let Some(full_sc) = spans.iter().find(|sc| {
            sc.len == tokens.len() && is_admin_prominence_span(sc) && is_fuzzy_eligible(&sc.raw_norm)
        }) else {
            return 0;
        };
        let exact_max_pop =
            max_exact_span_admin_pop(router, full_sc, block_map, admin_block_map);
        if exact_max_pop >= 175 {
            return 0;
        }
        let mut best_match: Option<(String, usize, u8, f64)> = None;
        let boot_slice = boot_admin_prefix_slice(&router.top_admins, &full_sc.raw_norm);
        let row_slices = admin_block_map
            .values()
            .map(|v| v.as_slice())
            .chain((!boot_slice.is_empty()).then_some(boot_slice));
        for rows in row_slices {
            if let Some((idx, dist, score, pop)) = fuzzy_find_in_sorted_rows_weighted(
                rows,
                &full_sc.raw_norm,
                |r| r.name_norm.as_str(),
                admin_weight,
            ) {
                let cand = &rows[idx];
                if cand.pop_q8 >= 175 && (cand.pop_q8 as u64) >= (exact_max_pop as u64) + 20 {
                    let cand_rank_pop = cand.pop_q8.saturating_add(if cand.layer <= LAYER_LOCALITY {
                        16
                    } else {
                        0
                    });
                    let better = best_match.as_ref().is_none_or(|(_, bd, bp, bs)| {
                        dist < *bd
                            || (dist == *bd
                                && (cand_rank_pop > *bp
                                    || (cand_rank_pop == *bp && score > *bs)
                                    || (cand_rank_pop == *bp && pop > 0 && score == *bs)))
                    });
                    if better {
                        best_match = Some((cand.name_norm.clone(), dist, cand_rank_pop, score));
                    }
                }
            }
        }
        if let Some((best_name, _, _, _)) = best_match {
            for r in collect_admin_shards_for_name(router, admin_block_map, &best_name, 175)
                .into_iter()
                .take(3)
            {
                let sid = r.shard_idx as usize;
                accum.masks[sid] |= full_sc.mask;
                let p = (r.pop_q8 as f64) / 255.0;
                let layer_mult = if r.layer <= LAYER_LOCALITY { 1.15 } else { 0.85 };
                accum.weight[sid] += (3.5 + p * p * 3.0) * layer_mult;
            }
            rescued_mask |= full_sc.mask;
        }
    } else if !admin_block_map.is_empty() || !router.top_admins.is_empty() {
        let mut seen_admin_fuzzy: HashSet<String> = HashSet::new();
        for sc in spans {
            if sc.len > 2
                || should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                || !is_admin_prominence_span(sc)
                || !is_fuzzy_eligible(&sc.raw_norm)
                || !seen_admin_fuzzy.insert(sc.raw_norm.clone())
            {
                continue;
            }
            let exact_row = sc
                .lookups
                .iter()
                .find_map(|(lk, _, _, _)| lookup_exact_row(router, lk, block_map));
            let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
            let is_uncovered_miss = exact_row.is_none() && has_uncovered_tok;
            let (is_obscure_post_comma, exact_pop) = if is_uncovered_miss {
                (false, 0)
            } else {
                is_obscure_post_comma_admin(rq, sc, block_map, admin_block_map)
            };
            if !is_uncovered_miss && !is_obscure_post_comma {
                continue;
            }
            let (min_pop_ed1, min_pop_ed2, min_pop_gap): (u8, u8, u8) = if is_uncovered_miss {
                (165, 195, 0)
            } else {
                (190, 205, 25)
            };
            let mut best_match: Option<(String, usize, u8, f64)> = None;
            let consider_cand = |best: &mut Option<(String, usize, u8, f64)>,
                                 cand: &RouterAdminRow,
                                 dist: usize,
                                 score: f64| {
                let min_pop = if dist <= 1 { min_pop_ed1 } else { min_pop_ed2 };
                let ok_dist = dist <= 1 || (dist == 2 && sc.raw_norm.chars().count() >= 7);
                let short_exact_to_4char =
                    is_obscure_post_comma && cand.name_norm.chars().count() < 5;
                if ok_dist
                    && !short_exact_to_4char
                    && cand.pop_q8 >= min_pop
                    && cand.pop_q8 >= exact_pop.saturating_add(min_pop_gap)
                {
                    let rank_pop = cand.pop_q8.saturating_add(if cand.layer <= LAYER_LOCALITY {
                        16
                    } else {
                        0
                    });
                    let better = best.as_ref().is_none_or(|(_, bd, bp, bs)| {
                        dist < *bd
                            || (dist == *bd
                                && (rank_pop > *bp || (rank_pop == *bp && score > *bs)))
                    });
                    if better {
                        *best = Some((cand.name_norm.clone(), dist, rank_pop, score));
                    }
                }
            };
            let boot_slice = boot_admin_prefix_slice(&router.top_admins, &sc.raw_norm);
            let row_slices = admin_block_map
                .values()
                .map(|v| v.as_slice())
                .chain((!boot_slice.is_empty()).then_some(boot_slice));
            for rows in row_slices {
                if let Some((idx, dist, score, _)) = fuzzy_find_in_sorted_rows_weighted(
                    rows,
                    &sc.raw_norm,
                    |r| r.name_norm.as_str(),
                    admin_weight,
                ) {
                    consider_cand(&mut best_match, &rows[idx], dist, score);
                }
            }
            if best_match.is_none() {
                for tv in early_transposition_variants(&sc.raw_norm) {
                    for cand in router.find_boot_admins(&tv) {
                        consider_cand(&mut best_match, cand, 1, 0.90);
                    }
                    for rows in admin_block_map.values() {
                        for cand in admin_block_exact_slice(rows, &tv) {
                            consider_cand(&mut best_match, cand, 1, 0.90);
                        }
                    }
                }
            }
            if let Some((top_name, top_dist, _, _)) = best_match {
                let min_pop = if top_dist <= 1 {
                    min_pop_ed1
                } else {
                    min_pop_ed2
                };
                // When an obscure exact small town exists (`exact_row.is_some()`), cap rescued
                // fuzzy city shards to 2 and moderate fuzzy weight so a 1-shard exact small town
                // remains in top-3 (`max_shards = 3`) alongside the rescued major city.
                let is_obscure_exact = is_obscure_post_comma && exact_row.is_some();
                let max_rescue_shards = if is_obscure_exact { 2 } else { 4 };
                let (w_base, w_pop) = if is_obscure_exact {
                    (1.35, 1.35)
                } else {
                    (2.2, 2.2)
                };
                if is_obscure_exact {
                    if let Some(ref erow) = exact_row {
                        if erow.shard_set.len() == 1 {
                            for esid in erow.shard_set.iter() {
                                let esid = esid as usize;
                                if esid < router.shards.len() {
                                    accum.has_prom[esid] = true;
                                }
                            }
                        }
                    }
                }
                for row in collect_admin_shards_for_name(router, admin_block_map, &top_name, min_pop)
                    .into_iter()
                    .take(max_rescue_shards)
                {
                    let sid = row.shard_idx as usize;
                    accum.masks[sid] |= sc.mask;
                    let p = (row.pop_q8 as f64) / 255.0;
                    accum.weight[sid] += w_base + p * p * w_pop;
                    if row.pop_q8 >= 155 {
                        accum.has_prom[sid] = true;
                    }
                    if row.pop_q8 >= 165 && matches!(row.layer, 3..=5) {
                        accum.push_hint_pt(sid, row.lat, row.lon);
                    }
                }
                rescued_mask |= sc.mask;
            }
        }
    }
    rescued_mask
}

/// Unified TXR4 `ADMIN_TRIGRAM` typo probe shared by both post-comma city typos and standalone
/// zero-hit place typos (`"10 Downing St, Kondon, UK"`, `"Parys"`, `"Tokio"`).
fn probe_router_trigrams(
    rq: &RouterQuery<'_>,
    cands: Vec<(u64, String)>,
    cfg: TrigramProbeCfg,
    accum: &mut RoutingAccum,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<bool> {
    let (router_path, router) = (rq.router_path, rq.router);
    let TrigramProbeCfg {
        min_pop_ed1,
        min_pop_ed2,
        max_take,
        base_weight,
        pop_weight,
        mark_prom,
    } = cfg;
    if cands.is_empty() {
        return Ok(true);
    }
    let mut tg_blocks: Vec<BlockRef> = Vec::new();
    let mut per_cand_tgs: Vec<(u64, String, Vec<String>)> = Vec::with_capacity(cands.len());
    for (cmask, key) in cands {
        let mut tgs = extract_trigrams(&key);
        // Prefer interior/trailing trigrams so char-0 typos (`"kondon"` -> `"ond"`, `"ndo"`, `"don"`) hit!
        if tgs.len() > 4 {
            tgs.drain(0..(tgs.len() - 4));
        }
        for tg in &tgs {
            if let Some(f) = router.find_trigram_block(tg) {
                if !tg_blocks.contains(&f.block) {
                    tg_blocks.push(f.block);
                }
            }
        }
        per_cand_tgs.push((cmask, key, tgs));
    }
    let mut loaded_tgs: Vec<Arc<Vec<crate::v4::TrigramRow>>> = Vec::with_capacity(tg_blocks.len());
    for bref in tg_blocks {
        if let Some(rows) =
            cache.get_router_trigram_block(router_path, router.compression, bref, missing)?
        {
            loaded_tgs.push(rows);
        }
    }
    if !missing.is_empty() {
        return Ok(false);
    }
    type TrigramMatch = (usize, u8, usize, u16, String);
    let n = router.shards.len();
    let mut resolved_cands: Vec<(u64, Vec<TrigramMatch>)> = Vec::with_capacity(per_cand_tgs.len());
    let mut hot_blocks: Vec<BlockRef> = Vec::new();
    for (cmask, key, tgs) in per_cand_tgs {
        let char_len = key.chars().count();
        let max_ed = if char_len >= 8 { 2 } else { 1 };
        let mut cand_counts: HashMap<(u16, String), (u8, usize)> = HashMap::new();
        for rows in &loaded_tgs {
            for tg in &tgs {
                if let Ok(idx) = rows.binary_search_by(|r| r.trigram.as_str().cmp(tg.as_str())) {
                    for &(sid, pop, ref name) in &rows[idx].entries {
                        cand_counts
                            .entry((sid, name.clone()))
                            .and_modify(|e| {
                                e.0 = e.0.max(pop);
                                e.1 += 1;
                            })
                            .or_insert((pop, 1));
                    }
                }
            }
        }
        let mut best_tg: Vec<TrigramMatch> = Vec::new();
        for ((sid, name), (pop, shared)) in cand_counts {
            if char_len >= 6 && shared < 2 {
                continue;
            }
            if name.chars().count().abs_diff(char_len) > max_ed {
                continue;
            }
            if let Some(ed) = damerau_levenshtein_bounded(&key, &name, max_ed) {
                if ed == 0
                    || (ed == 1 && pop >= min_pop_ed1)
                    || (ed == 2 && char_len >= 8 && pop >= min_pop_ed2)
                {
                    best_tg.push((ed, pop, shared, sid, name));
                }
            }
        }
        best_tg.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        if let Some((_, _, _, _, top_name)) = best_tg.first() {
            if let Some(hf) = find_str_fence(&router.hot_place_fences, top_name) {
                if !hot_blocks.contains(&hf.block) {
                    hot_blocks.push(hf.block);
                }
            }
        }
        resolved_cands.push((cmask, best_tg));
    }
    let mut tg_hot_map: AdminBlockMap = HashMap::new();
    for bref in hot_blocks {
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, bref, missing)?
        {
            tg_hot_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(false);
    }
    for (cmask, best_tg) in resolved_cands {
        if let Some((top_ed, _, _, _, top_name)) = best_tg.first() {
            let top_ed = *top_ed;
            let min_pop = if top_ed <= 1 { min_pop_ed1 } else { min_pop_ed2 };
            let resolved_rows =
                collect_admin_shards_for_name(router, &tg_hot_map, top_name, min_pop);
            if !resolved_rows.is_empty() {
                let ed_mult = if top_ed <= 1 { 1.0 } else { 0.7 };
                for row in resolved_rows.into_iter().take(max_take) {
                    let sidx = row.shard_idx as usize;
                    if sidx < n {
                        accum.masks[sidx] |= cmask;
                        let p = (row.pop_q8 as f64) / 255.0;
                        let layer_mult = if row.layer <= LAYER_LOCALITY { 1.1 } else { 0.85 };
                        accum.weight[sidx] +=
                            (base_weight + p * p * pop_weight) * ed_mult * layer_mult;
                        if mark_prom && row.pop_q8 >= 165 {
                            accum.has_prom[sidx] = true;
                        }
                        if row.pop_q8 >= 165 && matches!(row.layer, 3..=5) {
                            accum.push_hint_pt(sidx, row.lat, row.lon);
                        }
                    }
                }
                continue;
            }
        }
        for (ed, pop, _, sid, _) in best_tg.into_iter().take(max_take) {
            let sidx = sid as usize;
            if sidx < n {
                accum.masks[sidx] |= cmask;
                let p = (pop as f64) / 255.0;
                let ed_mult = if ed <= 1 { 1.0 } else { 0.7 };
                accum.weight[sidx] += (base_weight + p * p * pop_weight) * ed_mult;
                if mark_prom && pop >= 165 {
                    accum.has_prom[sidx] = true;
                }
            }
        }
    }
    Ok(true)
}

fn select_final_shards(
    router: &RouterRoot,
    tokens: &[String],
    focus_pt: Option<(f64, f64)>,
    is_unmatched_airport_query: bool,
    accum: &RoutingAccum,
) -> RoutedShardList {
    let n = router.shards.len();
    let mut ranked: Vec<(usize, u32, f64)> = (0..n)
        .filter(|&i| accum.masks[i] != 0)
        .map(|i| {
            let cov = accum.masks[i].count_ones();
            let prox = focus_pt
                .map(|(la, lo)| {
                    let d_km = dist_to_shard_bbox_km(la, lo, &router.shards[i]);
                    2.5 / (1.0 + d_km / 60.0)
                })
                .unwrap_or(0.0);
            (i, cov, accum.weight[i] + prox)
        })
        .collect();
    let score_of = |r: &(usize, u32, f64)| (r.1 as f64) * 1.15 + r.2;
    ranked.sort_by(|a, b| {
        score_of(b)
            .total_cmp(&score_of(a))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let is_dominant_standalone_admin = !accum.has_airport_probe.iter().any(|&b| b)
        && !(tokens.len() == 1 && !expand_metro_and_territory_code(&tokens[0]).is_empty())
        && accum.standalone_center_sid.is_some_and(|csid| {
            ranked.len() >= 2
                && ranked[0].0 == csid
                && ranked[0].1 >= ranked[1].1
                && score_of(&ranked[0]) - score_of(&ranked[1]) >= 0.70
        });
    let any_postal_shard = ranked.iter().any(|&(i, _, _)| accum.has_postal[i]);
    let top_has_postal = ranked.first().is_some_and(|&(i, _, _)| accum.has_postal[i]);
    let runner_up_prom = ranked.get(1).is_some_and(|r1| {
        accum.has_prom[r1.0]
            && r1.1 + 1 >= ranked[0].1
            && score_of(r1) + 1.8 >= score_of(&ranked[0])
    });
    let max_cov = ranked.iter().map(|r| r.1).max().unwrap_or(0);
    let mut selected_idxs: Vec<usize> = Vec::with_capacity(6);
    if !ranked.is_empty() {
        let top0 = ranked[0];
        let best_score = score_of(&top0);
        let top_cov = top0.1;
        selected_idxs.push(top0.0);
        let mut covered_mask = accum.masks[top0.0];

        let max_shards: usize = if tokens.len() <= 2 && top_has_postal {
            8
        } else if is_unmatched_airport_query {
            5
        } else {
            3
        };

        if !is_dominant_standalone_admin {
            if max_cov > top_cov {
                if let Some(&(ci, _, _)) = ranked.iter().find(|r| r.1 == max_cov) {
                    if !selected_idxs.contains(&ci) {
                        selected_idxs.push(ci);
                        covered_mask |= accum.masks[ci];
                    }
                }
            }

            let strict_single_winner = ranked.len() >= 2
                && !is_unmatched_airport_query
                && top0.1 > ranked[1].1
                && top0.2 >= ranked[1].2
                && max_cov == top0.1
                && !runner_up_prom
                && (!any_postal_shard || top_has_postal)
                && (top0.1 >= ranked[1].1 + 2 || score_of(&ranked[1]) < best_score * 0.72);

            let top0_np = (top0.1 as f64) * 1.15 + accum.weight[top0.0];

            for r in ranked.iter().skip(1) {
                if selected_idxs.len() >= max_shards {
                    break;
                }
                let (idx, cov, _) = *r;
                if selected_idxs.contains(&idx) {
                    continue;
                }
                let sc = score_of(r);
                let explains_new = (accum.masks[idx] & !covered_mask) != 0;
                let idx_np = (cov as f64) * 1.15 + accum.weight[idx];
                let strong_np_lead = top0.1 >= 2
                    && accum.has_prom[top0.0]
                    && !accum.has_prom[idx]
                    && !accum.has_postal[idx]
                    && top0_np >= idx_np + 2.2;
                let postal_ratio = if top_has_postal && tokens.len() >= 3 && !explains_new {
                    0.65
                } else {
                    0.40
                };
                let keep = (tokens.len() <= 2
                    && top_has_postal
                    && accum.has_postal[idx]
                    && cov >= top_cov
                    && sc >= best_score - 3.2)
                    || (!strict_single_winner && cov >= top_cov && sc >= best_score - 0.95)
                    || (!strict_single_winner
                        && selected_idxs.len() < 2
                        && (!strong_np_lead || explains_new))
                    || (!strict_single_winner
                        && accum.has_prom[idx]
                        && cov + 1 >= top_cov
                        && sc + 1.8 >= best_score)
                    || (explains_new
                        && ((cov >= max_cov.saturating_sub(1) && sc >= best_score * 0.50)
                            || (cov >= 2 && sc >= best_score * 0.65)))
                    || (!strict_single_winner
                        && accum.has_postal[idx]
                        && cov >= 2
                        && sc >= best_score * postal_ratio)
                    || (accum.has_airport_probe[idx] && sc >= best_score * 0.45);
                if keep {
                    selected_idxs.push(idx);
                    covered_mask |= accum.masks[idx];
                }
            }
            if selected_idxs.len() >= max_shards && tokens.len() >= 3 {
                for r in ranked.iter().skip(1) {
                    let (idx, cov, _) = *r;
                    if !selected_idxs.contains(&idx)
                        && (accum.masks[idx] & !covered_mask) != 0
                        && cov >= 2
                        && score_of(r) >= best_score * 0.42
                    {
                        selected_idxs.push(idx);
                        break;
                    }
                }
            }
        }
    }

    let mut out: RoutedShardList = selected_idxs
        .into_iter()
        .map(|i| {
            let s = &router.shards[i];
            (
                s.rel_path.clone(),
                Some(s.shard_root_end),
                accum.hint_pts[i].clone(),
                accum.postal_prom[i],
            )
        })
        .collect();
    if any_postal_shard && !top_has_postal {
        if let Some(&(pi, _, _)) = ranked.iter().find(|&&(i, _, _)| accum.has_postal[i]) {
            let ps = &router.shards[pi];
            if !out.iter().any(|(p, _, _, _)| p == &ps.rel_path) {
                out.push((
                    ps.rel_path.clone(),
                    Some(ps.shard_root_end),
                    accum.hint_pts[pi].clone(),
                    accum.postal_prom[pi],
                ));
            }
        }
    }
    if let Some((la, lo)) = focus_pt {
        let short_local_place = tokens.len() <= 3
            && !tokens.iter().any(|t| t.bytes().any(|b| b.is_ascii_digit()));
        for (idx, s) in pick_shards_for_point(&router.shards, la, lo, 2)
            .into_iter()
            .enumerate()
        {
            let already = out.iter().any(|(p, _, _, _)| p == &s.rel_path);
            let s_idx = router.shards.iter().position(|x| x.rel_path == s.rel_path);
            let local_cov = s_idx.map(|i| accum.masks[i].count_ones()).unwrap_or(0);
            if !already
                && (out.is_empty()
                    || (short_local_place && idx == 0)
                    || (local_cov > 0 && local_cov + 1 >= max_cov))
            {
                let hints = s_idx.map(|i| accum.hint_pts[i].clone()).unwrap_or_default();
                let pp = s_idx.map(|i| accum.postal_prom[i]).unwrap_or(0);
                out.push((s.rel_path.clone(), Some(s.shard_root_end), hints, pp));
            }
        }
    }
    out
}

fn accumulate_routed_spans(
    rq: &RouterQuery<'_>,
    exact_covered_mask: u64,
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
    accum: &mut RoutingAccum,
) {
    let RouterQuery {
        router,
        tokens,
        spans,
        ..
    } = *rq;
    let n = router.shards.len();
    let iata_direct_matched = is_iata_query(tokens)
        && (lookup_exact_set(router, &format!("{} airport", tokens[0]), block_map).is_some()
            || lookup_exact_set(router, &tokens[0], block_map).is_some());

    let mut street_phrase_mask = 0u64;
    let mut multi_admin_phrase_mask = 0u64;
    for sc in spans {
        if sc.len == 2
            && (sc
                .raw_norm
                .split_whitespace()
                .last()
                .is_some_and(is_bare_street_affix)
                || sc
                    .raw_norm
                    .split_whitespace()
                    .next()
                    .is_some_and(is_unambiguous_street_prefix))
            && sc
                .lookups
                .iter()
                .any(|(lk, _, _, _)| lookup_exact_set(router, lk, block_map).is_some())
        {
            street_phrase_mask |= sc.mask;
        }
        if sc.len >= 2
            && is_admin_prominence_span(sc)
            && sc.lookups.iter().any(|(lk, _, _, _)| {
                router
                    .find_boot_admins(lk)
                    .iter()
                    .any(|r| r.layer <= LAYER_LOCALITY && r.pop_q8 >= 200)
            })
        {
            multi_admin_phrase_mask |= sc.mask;
        }
    }

    let query_has_street_affix = tokens.iter().any(|t| is_bare_street_affix(t));
    let mut seen_routed_texts: HashSet<String> = HashSet::with_capacity(spans.len());

    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
            || !seen_routed_texts.insert(sc.raw_norm.clone())
            || (iata_direct_matched && sc.len == 1 && sc.raw_norm == "airport")
        {
            continue;
        }
        let is_postal_sub = (sc.len == 1
            && (is_international_postal_token(&sc.raw_norm)
                || (sc.raw_norm.len() == 4
                    && sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
                    && (sc.start > 0 || (tokens.len() == 2 && !query_has_street_affix)))))
            || (sc.len == 2
                && sc.raw_norm.len() >= 6
                && sc
                    .raw_norm
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sc.raw_norm.bytes().any(|b| b.is_ascii_digit())
                && is_international_postal_token(&sc.raw_norm.replace(' ', "")));

        let is_iata_first_tok = is_iata_query(tokens) && sc.len == 1 && sc.start == 0;
        let iata_airport_key = is_iata_first_tok.then(|| format!("{} airport", sc.raw_norm));
        let mut exact_hits: Vec<ResolvedAttrHit> = Vec::new();
        let mut matched_primary_or_fb = false;
        let mut seen_keys: Vec<String> = Vec::new();
        for (lk, _, is_exact, is_coemit) in &sc.lookups {
            if matched_primary_or_fb && !(*is_coemit && *is_exact) {
                continue;
            }
            if let Some(r) = lookup_exact_row(router, lk, block_map) {
                if seen_keys.contains(lk) {
                    continue;
                }
                seen_keys.push(lk.clone());
                let is_iata_ap_shortcircuit = iata_airport_key.as_deref() == Some(lk.as_str())
                    && expand_metro_and_territory_code(&sc.raw_norm).is_empty();
                if !*is_coemit || !*is_exact || is_iata_ap_shortcircuit {
                    matched_primary_or_fb = true;
                }
                exact_hits.push((r.shard_set, r.top_shards, lk.clone(), false));
            }
        }
        let resolved_hits: Vec<ResolvedAttrHit> = if !exact_hits.is_empty() {
            if exact_hits.len() == 1 && sc.len == tokens.len() && exact_hits[0].0.len() <= 2 {
                let fuzzy_pair = lookup_fuzzy_attr(router, &sc.raw_norm, block_map).or_else(|| {
                    if sc.len <= 2 {
                        early_transposition_variants(&sc.raw_norm)
                            .into_iter()
                            .find_map(|tv| {
                                lookup_exact_row(router, &tv, block_map)
                                    .map(|r| {
                                        let cnt = r.shard_set.len() as u64;
                                        (r.shard_set, r.top_shards, tv.clone(), 1usize, cnt)
                                    })
                                    .or_else(|| lookup_fuzzy_attr(router, &tv, block_map))
                            })
                    } else {
                        None
                    }
                });
                if let Some((fss, fts, fmk, 1, fw)) = fuzzy_pair {
                    if fw >= 3 {
                        let (mut ess, _, _, _) = exact_hits.remove(0);
                        ess.union_with(&fss);
                        vec![(ess, fts, fmk, true)]
                    } else {
                        exact_hits
                    }
                } else {
                    exact_hits
                }
            } else {
                exact_hits
            }
        } else {
            let fuzzy_pair = if sc.len <= 3 {
                lookup_fuzzy_attr(router, &sc.raw_norm, block_map).or_else(|| {
                    if sc.len <= 2 {
                        early_transposition_variants(&sc.raw_norm)
                            .into_iter()
                            .find_map(|tv| {
                                lookup_exact_row(router, &tv, block_map)
                                    .map(|r| {
                                        let cnt = r.shard_set.len() as u64;
                                        (r.shard_set, r.top_shards, tv.clone(), 1usize, cnt)
                                    })
                                    .or_else(|| lookup_fuzzy_attr(router, &tv, block_map))
                            })
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            match fuzzy_pair {
                Some((fss, fts, fmk, _, _)) if (sc.mask & !exact_covered_mask) != 0 => {
                    vec![(fss, fts, fmk, true)]
                }
                _ => Vec::new(),
            }
        };
        if resolved_hits.is_empty() {
            continue;
        }
        let is_multi_admin_subspan =
            sc.len == 1 && (sc.mask & multi_admin_phrase_mask) == sc.mask;
        let mut best_w_by_shard: HashMap<usize, f64> = HashMap::new();
        let mut union_shards = ShardSet::default();
        let mut best_by_shard: BTreeMap<usize, (u8, u8, Option<(f64, f64)>)> = BTreeMap::new();
        let mut any_non_fuzzy_subspan = false;
        let mut max_subspan_factor = 0.0f64;

        for (ss, inline_top_shards, matched_key, is_fuzzy_match) in &resolved_hits {
            let shard_cnt = ss.len().max(1) as f64;
            let subspan_factor = if (sc.len == 1 && (sc.mask & street_phrase_mask) == sc.mask)
                || is_multi_admin_subspan
            {
                0.15
            } else if *is_fuzzy_match {
                0.85
            } else {
                1.0
            };
            let is_exact_rare_long_phrase = !*is_fuzzy_match
                && sc.len >= 3
                && shard_cnt <= 8.0
                && (sc.len == tokens.len()
                    || (rq.clause_break_mask != 0
                        && sc.start == 0
                        && sc.len == first_clause_break(rq.clause_break_mask)));
            let base_w = (sc.len as f64).min(2.0) / shard_cnt;
            let full_phrase_bonus = if is_exact_rare_long_phrase {
                4.5 / shard_cnt.sqrt()
            } else {
                0.0
            };
            let weight = if is_postal_sub {
                base_w.max(0.55) * subspan_factor
            } else {
                base_w * subspan_factor + full_phrase_bonus
            };
            let is_airport_key_hit = iata_airport_key
                .as_deref()
                .is_some_and(|ak| matched_key == ak);
            for bit in ss.iter() {
                let bit = bit as usize;
                if bit < n {
                    accum.masks[bit] |= sc.mask;
                    best_w_by_shard
                        .entry(bit)
                        .and_modify(|w| *w = w.max(weight))
                        .or_insert(weight);
                    if is_exact_rare_long_phrase {
                        accum.has_prom[bit] = true;
                    }
                    if is_postal_sub {
                        accum.has_postal[bit] = true;
                    }
                    if is_airport_key_hit {
                        accum.has_airport_probe[bit] = true;
                    }
                }
            }
            union_shards.union_with(ss);
            if is_admin_prominence_span(sc) {
                for r in router.find_boot_admins(matched_key) {
                    let sid = r.shard_idx as usize;
                    if sid < n
                        && ss.contains(r.shard_idx)
                        && r.pop_q8 >= 170
                        && matches!(r.layer, 3..=5)
                    {
                        accum.push_hint_pt(sid, r.lat, r.lon);
                    }
                }
                for f in router.find_admin_prefix_blocks(matched_key, 2) {
                    if let Some(rows) = admin_block_map.get(&f.block.offset) {
                        for r in rows.iter() {
                            if r.name_norm == *matched_key
                                && matches!(r.layer, 3..=5)
                                && r.pop_q8 >= 165
                            {
                                let sid = r.shard_idx as usize;
                                if sid < n && ss.contains(r.shard_idx) {
                                    accum.push_hint_pt(sid, r.lat, r.lon);
                                }
                            }
                        }
                    }
                }
                if !is_multi_admin_subspan {
                    collect_admin_tiebreak_rows(
                        router,
                        admin_block_map,
                        matched_key,
                        ss,
                        inline_top_shards,
                        &mut best_by_shard,
                    );
                    any_non_fuzzy_subspan = true;
                    max_subspan_factor = max_subspan_factor.max(subspan_factor);
                }
            } else if shard_cnt > 1.0
                && is_postal_sub
                && tokens.len() <= 2
                && !inline_top_shards.is_empty()
            {
                for &(sid_u16, pop_u8) in inline_top_shards {
                    let sid = sid_u16 as usize;
                    if sid < n && ss.contains(sid_u16) {
                        accum.postal_prom[sid] = accum.postal_prom[sid].max(pop_u8);
                    }
                }
                let top_p = inline_top_shards.first().map(|&(_, p)| p).unwrap_or(0);
                let tail_p = inline_top_shards.last().map(|&(_, p)| p).unwrap_or(0);
                if tokens.len() == 1 || top_p > tail_p.saturating_add(4) || shard_cnt <= 6.0 {
                    for &(sid_u16, pop_u8) in inline_top_shards {
                        let sid = sid_u16 as usize;
                        if sid < n && ss.contains(sid_u16) {
                            let p = (pop_u8 as f64) / 255.0;
                            let mult = if tokens.len() == 1 { 1.4 } else { 0.45 };
                            accum.weight[sid] += p * p * 2.20 * mult * subspan_factor;
                        }
                    }
                }
            }
        }
        for (sid, w) in best_w_by_shard {
            accum.weight[sid] += w;
        }
        if any_non_fuzzy_subspan && union_shards.len() > 1 {
            apply_admin_tiebreak_from_map(
                router,
                best_by_shard,
                sc.len == tokens.len(),
                union_shards.len() as f64,
                max_subspan_factor,
                accum,
            );
        }
    }
}

fn apply_router_trigram_fallback(
    rq: &RouterQuery<'_>,
    (exact_covered_mask, admin_rescued_mask): (u64, u64),
    block_map: &AttrBlockMap,
    admin_block_map: &AdminBlockMap,
    accum: &mut RoutingAccum,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<bool> {
    if rq.router.trigram_fences.is_empty() {
        return Ok(true);
    }
    if rq.tokens.len() >= 2 && rq.clause_break_mask != 0 {
        let first_comma = first_clause_break(rq.clause_break_mask);
        let mut trigram_cands: Vec<(u64, String)> = Vec::new();
        for sc in rq.spans {
            let cl = sc.raw_norm.chars().count();
            if sc.start < first_comma
                || sc.len > 2
                || !(5..=32).contains(&cl)
                || !is_admin_prominence_span(sc)
                || sc.raw_norm.bytes().any(|b| b.is_ascii_digit())
                || trigram_cands.iter().any(|(_, k)| k == &sc.raw_norm)
            {
                continue;
            }
            let uncovered_miss = (sc.mask & !exact_covered_mask) != 0
                && !accum.masks.iter().any(|&m| (m & sc.mask) == sc.mask);
            // Multi-word post-comma city typos with a char-0 substitution (`"Zan Francisco"`,
            // `"Zan Fransisco"`) often have each single word in `ATTR` separately while the
            // 2-word phrase itself misses `ATTR` and `rescue_admin_typos` (same first-char scan).
            let missing_phrase_unrescued = sc.len == 2
                && cl >= 6
                && (sc.mask & admin_rescued_mask) != sc.mask
                && is_trailing_or_post_comma_span(rq.tokens, rq.clause_break_mask, sc)
                && !sc
                    .lookups
                    .iter()
                    .any(|(lk, _, _, _)| lookup_exact_set(rq.router, lk, block_map).is_some());
            // Obscure exact post-comma span (`<= 6` shards, `pop < 175`, uncorroborated) that
            // missed same-initial fuzzy rescue (e.g. char-0 typo matching a stray OSM POI).
            let obscure_unrescued = (sc.mask & admin_rescued_mask) != sc.mask
                && is_obscure_post_comma_admin(rq, sc, block_map, admin_block_map).0;
            if uncovered_miss || missing_phrase_unrescued || obscure_unrescued {
                trigram_cands.push((sc.mask, sc.raw_norm.clone()));
            }
        }
        trigram_cands.sort_by_key(|a| std::cmp::Reverse(a.1.len()));
        trigram_cands.truncate(2);
        if !trigram_cands.is_empty() {
            return probe_router_trigrams(
                rq,
                trigram_cands,
                TrigramProbeCfg {
                    min_pop_ed1: 170,
                    min_pop_ed2: 200,
                    max_take: 3,
                    base_weight: 2.4,
                    pop_weight: 2.4,
                    mark_prom: true,
                },
                accum,
                cache,
                missing,
            );
        }
    }
    let no_matched_shards = !accum.masks.iter().any(|&m| m != 0);
    let obscure_standalone_only = !no_matched_shards
        && admin_rescued_mask == 0
        && !accum.has_prom.iter().any(|&p| p);
    if (no_matched_shards || obscure_standalone_only)
        && rq.tokens.len() <= 3
        && !rq.tokens.iter().any(|t| t.bytes().any(|b| b.is_ascii_digit()))
    {
        if let Some(full_sc) = rq
            .spans
            .iter()
            .find(|sc| sc.len == rq.tokens.len() && is_admin_prominence_span(sc))
        {
            let cl = full_sc.raw_norm.chars().count();
            if (4..=40).contains(&cl) {
                let (min_ed1, min_ed2) = if no_matched_shards { (165, 195) } else { (190, 210) };
                return probe_router_trigrams(
                    rq,
                    vec![(full_sc.mask, full_sc.raw_norm.clone())],
                    TrigramProbeCfg {
                        min_pop_ed1: min_ed1,
                        min_pop_ed2: min_ed2,
                        max_take: if no_matched_shards { 4 } else { 2 },
                        base_weight: if no_matched_shards { 3.0 } else { 2.0 },
                        pop_weight: if no_matched_shards { 3.0 } else { 2.0 },
                        mark_prom: false,
                    },
                    accum,
                    cache,
                    missing,
                );
            }
        }
    }
    Ok(true)
}

pub(super) fn route_query_shards(
    rq: &RouterQuery<'_>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RoutedShardList>> {
    let RouterQuery {
        router_path,
        router,
        tokens,
        spans,
        clause_break_mask,
        focus_pt,
    } = *rq;
    if let Some(fast) = try_boot_fast_path(router, tokens, spans, focus_pt) {
        return Ok(Some(fast));
    }

    let n = router.shards.len();
    let mut needed: Vec<BlockRef> = Vec::new();
    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
            || should_skip_long_span(tokens, sc.start, sc.len)
        {
            continue;
        }
        for (lk, score, is_exact, is_coemit) in &sc.lookups {
            if !*is_exact && !*is_coemit && *score < 0.95 {
                continue;
            }
            if let Some(f) = router.find_attr_block(lk) {
                if !needed.contains(&f.block) {
                    needed.push(f.block);
                }
            }
        }
    }
    let mut block_map: AttrBlockMap = HashMap::new();
    for bref in needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    let mut admin_block_map: AdminBlockMap = HashMap::new();
    if !missing.is_empty() {
        return Ok(None);
    }

    let mut exact_covered_mask = 0u64;
    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
            continue;
        }
        if sc
            .lookups
            .iter()
            .any(|(lk, _, _, _)| lookup_exact_set(router, lk, &block_map).is_some())
        {
            exact_covered_mask |= sc.mask;
        }
    }

    let airport_tok_mask: u64 = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| i < 64 && is_airport_keyword(t))
        .fold(0u64, |acc, (i, _)| acc | (1u64 << i));
    let is_explicit_airport_query = airport_tok_mask != 0
        && tokens.len() >= 3
        && !tokens.iter().any(|t| t.bytes().any(|b| b.is_ascii_digit()));
    let has_exact_multi_airport_span = is_explicit_airport_query
        && spans.iter().any(|sc| {
            sc.len >= 2
                && (sc.mask & airport_tok_mask) != 0
                && sc
                    .lookups
                    .iter()
                    .any(|(lk, _, _, _)| lookup_exact_set(router, lk, &block_map).is_some())
        });
    let mut airport_needed: Vec<BlockRef> = Vec::new();
    let airport_probes = if is_explicit_airport_query && !has_exact_multi_airport_span {
        collect_airport_probes(
            router,
            tokens,
            clause_break_mask,
            airport_tok_mask,
            &block_map,
            &mut airport_needed,
        )
    } else {
        Vec::new()
    };

    if !prefetch_fuzzy_router_blocks(
        rq,
        exact_covered_mask,
        airport_needed,
        &mut block_map,
        &mut admin_block_map,
        cache,
        missing,
    )? {
        return Ok(None);
    }

    let mut accum = RoutingAccum::new(n);
    accumulate_routed_spans(rq, exact_covered_mask, &block_map, &admin_block_map, &mut accum);

    // Co-occurrence boost: postal code + >= 1 other token in the same shard.
    for i in 0..n {
        if accum.has_postal[i] && accum.masks[i].count_ones() >= 2 {
            accum.weight[i] += 1.25;
        }
    }
    for (pkey, pmask, is_post_comma) in &airport_probes {
        if let Some(row) = lookup_exact_row(router, pkey, &block_map) {
            let scnt = (row.shard_set.len().max(1) as f64).min(4.0);
            let w = if *is_post_comma { 2.8 / scnt } else { 1.8 / scnt };
            for bit in row.shard_set.iter() {
                let b = bit as usize;
                if b < n {
                    accum.masks[b] |= *pmask;
                    accum.weight[b] += w;
                    accum.has_airport_probe[b] = true;
                }
            }
        }
    }

    let admin_rescued_mask = rescue_admin_typos(
        rq,
        exact_covered_mask,
        &block_map,
        &admin_block_map,
        &mut accum,
    );

    if !apply_router_trigram_fallback(
        rq,
        (exact_covered_mask, admin_rescued_mask),
        &block_map,
        &admin_block_map,
        &mut accum,
        cache,
        missing,
    )? {
        return Ok(None);
    }

    Ok(Some(select_final_shards(
        router,
        tokens,
        focus_pt,
        is_explicit_airport_query && !has_exact_multi_airport_span,
        &accum,
    )))
}

pub(super) fn pick_shards_for_point(
    shards: &[ShardCatalogEntry],
    lat: f64,
    lon: f64,
    max_shards: usize,
) -> Vec<&ShardCatalogEntry> {
    let mut hits: Vec<&ShardCatalogEntry> = shards
        .iter()
        .filter(|s| lat >= s.min_lat && lat <= s.max_lat && lon >= s.min_lon && lon <= s.max_lon)
        .collect();
    if hits.is_empty() {
        if let Some(best) = shards.iter().min_by(|a, b| {
            dist_to_shard_bbox_km(lat, lon, a).total_cmp(&dist_to_shard_bbox_km(lat, lon, b))
        }) {
            hits.push(best);
        }
    } else {
        hits.sort_by(|a, b| {
            let area_a = (a.max_lat - a.min_lat).abs() * (a.max_lon - a.min_lon).abs();
            let area_b = (b.max_lat - b.min_lat).abs() * (b.max_lon - b.min_lon).abs();
            area_a.total_cmp(&area_b).then_with(|| {
                let da = haversine_meters(
                    lat,
                    lon,
                    0.5 * (a.min_lat + a.max_lat),
                    0.5 * (a.min_lon + a.max_lon),
                );
                let db = haversine_meters(
                    lat,
                    lon,
                    0.5 * (b.min_lat + b.max_lat),
                    0.5 * (b.min_lon + b.max_lon),
                );
                da.total_cmp(&db)
            })
        });
    }
    hits.truncate(max_shards.max(1));
    hits
}

pub(super) fn pick_shard_for_point(
    shards: &[ShardCatalogEntry],
    lat: f64,
    lon: f64,
) -> Option<&ShardCatalogEntry> {
    pick_shards_for_point(shards, lat, lon, 1).into_iter().next()
}

pub(super) fn dist_to_shard_bbox_km(lat: f64, lon: f64, s: &ShardCatalogEntry) -> f64 {
    let cla = lat.clamp(s.min_lat, s.max_lat);
    let clo = lon.clamp(s.min_lon, s.max_lon);
    haversine_meters(lat, lon, cla, clo) / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{Compression, TXG_VERSION};

    #[test]
    fn collect_admin_shards_for_name_prefers_locality_and_consults_boot_admins() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let sf_city = RouterAdminRow {
            name_norm: "san francisco".into(),
            shard_idx: 0,
            layer: LAYER_LOCALITY,
            pop_q8: 220,
            lat: 37.77,
            lon: -122.42,
            display_name: "San Francisco".into(),
        };
        let wake_landmark = RouterAdminRow {
            name_norm: "san francisco".into(),
            shard_idx: 1,
            layer: LAYER_LANDMARK,
            pop_q8: 240,
            lat: 19.28,
            lon: 166.65,
            display_name: "Wake Island".into(),
        };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![mk_shard("us_ca"), mk_shard("oceania_other")],
            attr_fences: Vec::new(),
            admin_fences: Vec::new(),
            hot_place_fences: Vec::new(),
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: vec![sf_city.clone()],
        };
        let mut admin_map: AdminBlockMap = HashMap::new();
        admin_map.insert(0, Arc::new(vec![wake_landmark]));

        let hits = collect_admin_shards_for_name(&router, &admin_map, "san francisco", 165);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].shard_idx, 0, "LAYER_LOCALITY from top_admins must outrank higher-pop LAYER_LANDMARK");
        assert_eq!(hits[1].shard_idx, 1);
    }

    #[test]
    fn rescue_admin_typos_recovers_obscure_post_comma_city_typo_in_long_queries() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let mut ss_both = ShardSet::empty();
        ss_both.insert(0);
        ss_both.insert(1);
        let mut ss_us_ca = ShardSet::empty();
        ss_us_ca.insert(0);
        let mut ss_af_west = ShardSet::empty();
        ss_af_west.insert(1);
        let mut ss_typo_multi = ShardSet::empty();
        ss_typo_multi.insert(1);
        ss_typo_multi.insert(2);
        ss_typo_multi.insert(3);

        let attr_rows = vec![
            AttrShardRow {
                attr_norm: "mission".into(),
                shard_mask: 0,
                shard_set: ss_both.clone(),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "mission st".into(),
                shard_mask: 0,
                shard_set: ss_us_ca.clone(),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "san".into(),
                shard_mask: 0,
                shard_set: ss_af_west.clone(),
                top_shards: Vec::new(),
            },
            // Obscure exact OSM typo POI across 3 shards (`<= 6`, `pop=164 < 175`).
            AttrShardRow {
                attr_norm: "san fransisco".into(),
                shard_mask: 0,
                shard_set: ss_typo_multi,
                top_shards: vec![(1, 164)],
            },
        ];
        let attr_block = BlockRef {
            offset: 128,
            comp_len: 64,
            raw_len: 64,
        };
        let hot_block = BlockRef {
            offset: 256,
            comp_len: 64,
            raw_len: 64,
        };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![
                mk_shard("us_ca"),
                mk_shard("af_west"),
                mk_shard("ar_uy_cl"),
                mk_shard("co_pe_ec"),
            ],
            attr_fences: vec![StrFence {
                first_key: "mission".into(),
                block: attr_block,
            }],
            admin_fences: Vec::new(),
            hot_place_fences: vec![StrFence {
                first_key: "san francisco".into(),
                block: hot_block,
            }],
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: vec![RouterAdminRow {
                name_norm: "lyon".into(),
                shard_idx: 1,
                layer: LAYER_LOCALITY,
                pop_q8: 220,
                lat: 45.76,
                lon: 4.83,
                display_name: "Lyon".into(),
            }],
        };
        let mut block_map: AttrBlockMap = HashMap::new();
        block_map.insert(attr_block.offset, Arc::new(attr_rows));
        // `"san francisco"` lives in `hot_place_fences` (even when absent from `top_admins`),
        // alongside a higher-pop `LAYER_LANDMARK` alias in another shard.
        let mut admin_block_map: AdminBlockMap = HashMap::new();
        admin_block_map.insert(
            hot_block.offset,
            Arc::new(vec![
                RouterAdminRow {
                    name_norm: "san francisco".into(),
                    shard_idx: 3,
                    layer: LAYER_LANDMARK,
                    pop_q8: 234,
                    lat: 19.28,
                    lon: 166.65,
                    display_name: "Wake Island".into(),
                },
                RouterAdminRow {
                    name_norm: "san francisco".into(),
                    shard_idx: 0,
                    layer: LAYER_LOCALITY,
                    pop_q8: 224,
                    lat: 37.77,
                    lon: -122.42,
                    display_name: "San Francisco".into(),
                },
            ]),
        );

        // Multi-clause address query (`tokens.len() == 5 > 3`) where `"san fransisco"` has an
        // obscure exact hit in `af_west`/`ar_uy_cl`/`co_pe_ec` that covers `exact_covered_mask`.
        let tokens: Vec<String> = ["4865", "mission", "st", "san", "fransisco"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let clause_break_mask = 1u64 << 2; // comma after "st"
        let spans = build_query_spans(&tokens, 0, 0, clause_break_mask);
        let rq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &tokens,
            spans: &spans,
            clause_break_mask,
            focus_pt: None,
        };
        let exact_covered_mask = 0b11110u64;
        let mut accum = RoutingAccum::new(4);
        accumulate_routed_spans(&rq, exact_covered_mask, &block_map, &admin_block_map, &mut accum);
        rescue_admin_typos(&rq, exact_covered_mask, &block_map, &admin_block_map, &mut accum);

        let selected = select_final_shards(&router, &tokens, None, false, &accum);
        assert_eq!(
            selected[0].0, "shards/us_ca.txg",
            "obscure exact OSM typo POI must not block fuzzy major-city rescue: {:?}",
            selected
        );

        // Guardrail: short 5-char exact town ("Lyons") must NOT be hijacked by "Lyon".
        let mut block_map_lyons: AttrBlockMap = HashMap::new();
        block_map_lyons.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "lyons".into(),
                    shard_mask: 0,
                    shard_set: ss_us_ca,
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "main st".into(),
                    shard_mask: 0,
                    shard_set: ss_both,
                    top_shards: Vec::new(),
                },
            ]),
        );
        let mut router_lyons = router.clone();
        router_lyons.attr_fences[0].first_key = "lyons".into();
        let ltoks: Vec<String> = ["10", "main", "st", "lyons"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let lspans = build_query_spans(&ltoks, 0, 0, 1u64 << 2);
        let lrq = RouterQuery {
            router_path: "router.txg",
            router: &router_lyons,
            tokens: &ltoks,
            spans: &lspans,
            clause_break_mask: 1u64 << 2,
            focus_pt: None,
        };
        let mut laccum = RoutingAccum::new(4);
        accumulate_routed_spans(&lrq, 0b1110, &block_map_lyons, &admin_block_map, &mut laccum);
        rescue_admin_typos(&lrq, 0b1110, &block_map_lyons, &admin_block_map, &mut laccum);
        assert_eq!(
            laccum.masks[1] & (1u64 << 3),
            0,
            "short 5-char exact town 'lyons' must not fuzzy-rescue onto 'lyon'"
        );

        // Guardrail: a 6+ char real town corroborated by a prominent post-comma country/state
        // sharing the same shard must NOT trigger obscure-typo rescue.
        let mut ss_fr = ShardSet::empty();
        ss_fr.insert(2);
        let mut block_map_corr: AttrBlockMap = HashMap::new();
        block_map_corr.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "france".into(),
                    shard_mask: 0,
                    shard_set: ss_fr.clone(),
                    top_shards: vec![(2, 240)],
                },
                AttrShardRow {
                    attr_norm: "san fransisco".into(),
                    shard_mask: 0,
                    shard_set: ss_fr,
                    top_shards: Vec::new(),
                },
            ]),
        );
        let mut router_corr = router.clone();
        router_corr.attr_fences[0].first_key = "france".into();
        let ctoks: Vec<String> = ["10", "main", "st", "san", "fransisco", "france"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let cbreaks = (1u64 << 2) | (1u64 << 4);
        let cspans = build_query_spans(&ctoks, 0, 0, cbreaks);
        let crq = RouterQuery {
            router_path: "router.txg",
            router: &router_corr,
            tokens: &ctoks,
            spans: &cspans,
            clause_break_mask: cbreaks,
            focus_pt: None,
        };
        let sf_span = cspans
            .iter()
            .find(|s| s.raw_norm == "san fransisco")
            .unwrap();
        assert!(
            !is_obscure_post_comma_admin(&crq, sf_span, &block_map_corr, &admin_block_map).0,
            "post-comma town corroborated by a narrow prominent admin in the same shard must not trigger obscure-typo rescue"
        );

        // Broad multi-shard country (`"usa"` spanning 3+ shards including the obscure typo's shard)
        // must NOT falsely corroborate `"san fransisco"` — `"4865 Mission St, San Fransisco, USA"`
        // must still rescue to `us_ca`.
        let mut ss_usa = ShardSet::empty();
        ss_usa.insert(0);
        ss_usa.insert(1);
        ss_usa.insert(2);
        let mut ss_typo_wa = ShardSet::empty();
        ss_typo_wa.insert(1);
        let mut block_map_usa: AttrBlockMap = HashMap::new();
        block_map_usa.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "mission st".into(),
                    shard_mask: 0,
                    shard_set: ss_usa.clone(),
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "san fransisco".into(),
                    shard_mask: 0,
                    shard_set: ss_typo_wa,
                    top_shards: vec![(1, 164)],
                },
                AttrShardRow {
                    attr_norm: "usa".into(),
                    shard_mask: 0,
                    shard_set: ss_usa,
                    top_shards: vec![(0, 240), (1, 240), (2, 240)],
                },
            ]),
        );
        let utoks: Vec<String> = ["4865", "mission", "st", "san", "fransisco", "usa"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let ubreaks = (1u64 << 2) | (1u64 << 4);
        let uspans = build_query_spans(&utoks, 0, 0, ubreaks);
        let urq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &utoks,
            spans: &uspans,
            clause_break_mask: ubreaks,
            focus_pt: None,
        };
        let usf_span = uspans
            .iter()
            .find(|s| s.raw_norm == "san fransisco")
            .unwrap();
        assert!(
            is_obscure_post_comma_admin(&urq, usf_span, &block_map_usa, &admin_block_map).0,
            "broad multi-shard country ('usa') must NOT falsely corroborate obscure typo POI"
        );

        // Short 3-token comma query (`"Alcatraz, San Fransisco"`) and early-transposition query
        // (`"4865 Mission St, Asn Francisco"`) must both rescue `"san francisco"` from `hot_place_fences`.
        let atoks: Vec<String> = ["alcatraz", "san", "fransisco"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let aspans = build_query_spans(&atoks, 0, 0, 1u64 << 0);
        let arq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &atoks,
            spans: &aspans,
            clause_break_mask: 1u64 << 0,
            focus_pt: None,
        };
        let mut aaccum = RoutingAccum::new(4);
        rescue_admin_typos(&arq, 0b111, &block_map, &admin_block_map, &mut aaccum);
        assert_ne!(
            aaccum.masks[0] & 0b110,
            0,
            "3-token comma query 'Alcatraz, San Fransisco' must rescue us_ca"
        );

        let ttoks: Vec<String> = ["4865", "mission", "st", "asn", "francisco"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let tspans = build_query_spans(&ttoks, 0, 0, 1u64 << 2);
        let trq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &ttoks,
            spans: &tspans,
            clause_break_mask: 1u64 << 2,
            focus_pt: None,
        };
        let mut taccum = RoutingAccum::new(4);
        rescue_admin_typos(&trq, 0b11110, &block_map, &admin_block_map, &mut taccum);
        assert_ne!(
            taccum.masks[0] & (0b11 << 3),
            0,
            "early transposition 'Asn Francisco' must rescue via hot_place_fences admin_block_map"
        );
    }

    #[test]
    fn rescue_obscure_small_town_keeps_exact_shard_open_when_major_city_spans_many_shards() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let mut ss_all = ShardSet::empty();
        for sid in 0..4u16 {
            ss_all.insert(sid);
        }
        let mut ss_town = ShardSet::empty();
        ss_town.insert(3);
        let attr_block = BlockRef {
            offset: 128,
            comp_len: 64,
            raw_len: 64,
        };
        let hot_block = BlockRef {
            offset: 256,
            comp_len: 64,
            raw_len: 64,
        };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![
                mk_shard("cl"),
                mk_shard("es"),
                mk_shard("do"),
                mk_shard("small_town"),
            ],
            attr_fences: vec![StrFence {
                first_key: "main st".into(),
                block: attr_block,
            }],
            admin_fences: Vec::new(),
            hot_place_fences: vec![StrFence {
                first_key: "santiago".into(),
                block: hot_block,
            }],
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: Vec::new(),
        };
        let mut block_map: AttrBlockMap = HashMap::new();
        block_map.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "main st".into(),
                    shard_mask: 0,
                    shard_set: ss_all,
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "santiaga".into(),
                    shard_mask: 0,
                    shard_set: ss_town,
                    top_shards: Vec::new(),
                },
            ]),
        );
        let mut admin_block_map: AdminBlockMap = HashMap::new();
        admin_block_map.insert(
            hot_block.offset,
            Arc::new(vec![
                RouterAdminRow {
                    name_norm: "santiago".into(),
                    shard_idx: 0,
                    layer: LAYER_LOCALITY,
                    pop_q8: 230,
                    lat: -33.45,
                    lon: -70.66,
                    display_name: "Santiago".into(),
                },
                RouterAdminRow {
                    name_norm: "santiago".into(),
                    shard_idx: 1,
                    layer: LAYER_LOCALITY,
                    pop_q8: 220,
                    lat: 42.88,
                    lon: -8.54,
                    display_name: "Santiago".into(),
                },
                RouterAdminRow {
                    name_norm: "santiago".into(),
                    shard_idx: 2,
                    layer: LAYER_LOCALITY,
                    pop_q8: 215,
                    lat: 19.45,
                    lon: -70.70,
                    display_name: "Santiago".into(),
                },
            ]),
        );
        let tokens: Vec<String> = ["10", "main", "st", "santiaga"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let spans = build_query_spans(&tokens, 0, 0, 1u64 << 2);
        let rq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &tokens,
            spans: &spans,
            clause_break_mask: 1u64 << 2,
            focus_pt: None,
        };
        let mut accum = RoutingAccum::new(4);
        accumulate_routed_spans(&rq, 0b1110, &block_map, &admin_block_map, &mut accum);
        rescue_admin_typos(&rq, 0b1110, &block_map, &admin_block_map, &mut accum);
        let selected = select_final_shards(&router, &tokens, None, false, &accum);
        assert!(
            selected.iter().any(|(p, _, _, _)| p == "shards/small_town.txg"),
            "exact small-town shard must remain in top-3 alongside rescued multi-shard major city: {:?}",
            selected
        );
    }

    #[test]
    fn select_final_shards_prunes_spurious_postal_collisions_and_weak_namesakes() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![mk_shard("us_ca"), mk_shard("sea_id_ph"), mk_shard("pl_pl")],
            attr_fences: Vec::new(),
            admin_fences: Vec::new(),
            hot_place_fences: Vec::new(),
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: Vec::new(),
        };
        // Case 1: Strict single winner with postal code must not drag in lower-coverage postal collisions.
        let mut accum = RoutingAccum::new(3);
        accum.masks[0] = 0b1111110; // 6 tokens (mission st, san francisco, ca, 94112)
        accum.weight[0] = 6.5;
        accum.has_postal[0] = true;
        accum.has_prom[0] = true;
        accum.masks[1] = 0b1011000; // 3 tokens (san francisco, 94112)
        accum.weight[1] = 2.8;
        accum.has_postal[1] = true;
        accum.masks[2] = 0b1100000; // 2 tokens (ca, 94112)
        accum.weight[2] = 2.0;
        accum.has_postal[2] = true;
        let tokens: Vec<String> = ["4865", "mission", "st", "san", "francisco", "ca", "94112"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let selected = select_final_shards(&router, &tokens, None, false, &accum);
        assert_eq!(selected.len(), 1, "strict postal winner must not open colliding shards: {:?}", selected);
        assert_eq!(selected[0].0, "shards/us_ca.txg");

        // Case 2: Equal-coverage non-prominent namesake trailing by >= 2.2 non-proximity points is pruned.
        let mut accum2 = RoutingAccum::new(3);
        accum2.masks[0] = 0b11110; // 4 tokens
        accum2.weight[0] = 4.6;
        accum2.has_prom[0] = true;
        accum2.masks[1] = 0b11110; // same 4 tokens, obscure non-prominent namesake
        accum2.weight[1] = 1.2;
        let tokens2: Vec<String> = ["315", "rue", "st", "olivier", "quebec"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let selected2 = select_final_shards(&router, &tokens2, None, false, &accum2);
        assert_eq!(selected2.len(), 1, "weak non-prominent namesake must be pruned: {:?}", selected2);
        assert_eq!(selected2[0].0, "shards/us_ca.txg");
    }

    #[test]
    fn prefix_street_phrase_downweights_bare_name_and_prunes_namesake_shard() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let mut ss_qc = ShardSet::empty();
        ss_qc.insert(0);
        let mut ss_both = ShardSet::empty();
        ss_both.insert(0);
        ss_both.insert(1);
        let attr_block = BlockRef { offset: 128, comp_len: 64, raw_len: 64 };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![mk_shard("ca_qc"), mk_shard("fr_east")],
            attr_fences: vec![StrFence {
                first_key: "beauchemin".into(),
                block: attr_block,
            }],
            admin_fences: Vec::new(),
            hot_place_fences: Vec::new(),
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: Vec::new(),
        };
        let mut block_map: AttrBlockMap = HashMap::new();
        block_map.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "beauchemin".into(),
                    shard_mask: 0,
                    shard_set: ss_both.clone(),
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "rue beauchemin".into(),
                    shard_mask: 0,
                    shard_set: ss_qc,
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "saint felicien".into(),
                    shard_mask: 0,
                    shard_set: ss_both,
                    top_shards: Vec::new(),
                },
            ]),
        );
        let admin_block_map: AdminBlockMap = HashMap::new();
        let tokens: Vec<String> = ["974", "rue", "beauchemin", "st", "felicien"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let spans = build_query_spans(&tokens, 0, 0, 0);
        let rq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &tokens,
            spans: &spans,
            clause_break_mask: 0,
            focus_pt: None,
        };
        let mut accum = RoutingAccum::new(2);
        accumulate_routed_spans(&rq, 0b11110, &block_map, &admin_block_map, &mut accum);
        let selected = select_final_shards(&router, &tokens, None, false, &accum);
        assert_eq!(
            selected.len(),
            1,
            "shard matching full prefix street + town must prune namesake missing the street: {:?}",
            selected
        );
        assert_eq!(selected[0].0, "shards/ca_qc.txg");
    }

    #[test]
    fn exact_long_rare_phrase_beats_piecewise_major_city_prefix_collision() {
        let mk_shard = |id: &str| ShardCatalogEntry {
            shard_id: id.to_string(),
            rel_path: format!("shards/{id}.txg"),
            min_lat: 0.0,
            min_lon: 0.0,
            max_lat: 1.0,
            max_lon: 1.0,
            entity_count: 10,
            address_count: 10,
            shard_root_end: 64,
        };
        let mut ss_qc = ShardSet::empty();
        ss_qc.insert(0);
        let mut ss_major = ShardSet::empty();
        ss_major.insert(1);
        ss_major.insert(2);
        let mut ss_all = ShardSet::empty();
        ss_all.insert(0);
        ss_all.insert(1);
        ss_all.insert(2);
        let attr_block = BlockRef { offset: 128, comp_len: 64, raw_len: 64 };
        let router = RouterRoot {
            version: TXG_VERSION,
            compression: Compression::None,
            shards: vec![mk_shard("ca_qc"), mk_shard("af_east"), mk_shard("us_mo")],
            attr_fences: vec![StrFence {
                first_key: "du".into(),
                block: attr_block,
            }],
            admin_fences: Vec::new(),
            hot_place_fences: Vec::new(),
            trigram_fences: Vec::new(),
            postal_prefixes: Vec::new(),
            top_admins: vec![
                RouterAdminRow {
                    name_norm: "st louis".into(),
                    display_name: "Saint-Louis".into(),
                    shard_idx: 1,
                    layer: LAYER_LOCALITY,
                    pop_q8: 230,
                    lat: 0.5,
                    lon: 0.5,
                },
                RouterAdminRow {
                    name_norm: "st louis".into(),
                    display_name: "St. Louis".into(),
                    shard_idx: 2,
                    layer: LAYER_LOCALITY,
                    pop_q8: 235,
                    lat: 0.5,
                    lon: 0.5,
                },
            ],
        };
        let mut block_map: AttrBlockMap = HashMap::new();
        block_map.insert(
            attr_block.offset,
            Arc::new(vec![
                AttrShardRow {
                    attr_norm: "du".into(),
                    shard_mask: 0,
                    shard_set: ss_all.clone(),
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "ha".into(),
                    shard_mask: 0,
                    shard_set: ss_all.clone(),
                    top_shards: Vec::new(),
                },
                AttrShardRow {
                    attr_norm: "st louis".into(),
                    shard_mask: 0,
                    shard_set: ss_major,
                    top_shards: vec![(2, 235), (1, 230)],
                },
                AttrShardRow {
                    attr_norm: "st louis du ha ha".into(),
                    shard_mask: 0,
                    shard_set: ss_qc,
                    top_shards: vec![(0, 140)],
                },
            ]),
        );
        let admin_block_map: AdminBlockMap = HashMap::new();
        let tokens: Vec<String> = ["st", "louis", "du", "ha", "ha"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let spans = build_query_spans(&tokens, 0, 0, 0);
        let rq = RouterQuery {
            router_path: "router.txg",
            router: &router,
            tokens: &tokens,
            spans: &spans,
            clause_break_mask: 0,
            focus_pt: None,
        };
        let mut accum = RoutingAccum::new(3);
        accumulate_routed_spans(&rq, 0b11111, &block_map, &admin_block_map, &mut accum);
        let selected = select_final_shards(&router, &tokens, None, false, &accum);
        assert_eq!(
            selected.first().map(|s| s.0.as_str()),
            Some("shards/ca_qc.txg"),
            "exact 5-token full-query match must outrank piecewise major-city prefix + fragment collisions: {:?}",
            selected
        );
    }
}
