//! Global shard routing (`router.txg` ATTR + ADMIN prominence) and query span generation.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use texspace_spatial::haversine_meters;
use texspace_text::{
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_international_postal_token,
    normalize_attribute, romanize_to_latin_variants, strip_directional_affix,
};
use texspace_text::query_parse::*;

use crate::codec::BlockRef;
use crate::format::*;
use crate::v3::ShardSet;
use super::cache::TxgCache;
use super::fuzzy::{
    early_transposition_variants, find_neighbor_str_fences, fuzzy_find_in_sorted_rows_weighted,
    is_fuzzy_eligible,
};
use super::types::*;

#[derive(Clone, Debug)]
pub(super) struct SpanCandidate {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) mask: u64,
    pub(super) raw_norm: String,
    /// `(lookup_norm, text_score, is_exact, is_coemit)`
    pub(super) lookups: Vec<(String, f64, bool, bool)>,
}


pub(super) fn build_query_spans(
    tokens: &[String],
    unit_mask: u64,
    paren_mask: u64,
    clause_break_mask: u64,
) -> Vec<SpanCandidate> {
    let subseqs = enumerate_subsequences_with_paren(tokens, 8, unit_mask, paren_mask);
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

        // 1a. Standalone 3-letter ASCII IATA airport code priority (`"lhr"` -> `"lhr airport"`):
        // checked before the bare 3-letter token so `router.txg` routes directly to the exact
        // airport shard (avoiding Arabic/street transliteration collisions), while non-airport
        // 3-letter codes like `"nyc"` fall straight through to the verbatim token.
        if tokens.len() == 1
            && sub.len == 1
            && sub.text.len() == 3
            && sub.text.bytes().all(|b| b.is_ascii_alphabetic())
        {
            push_lk(format!("{} airport", sub.text), 1.0, true, true);
        }

        // 1a2. Spaced Canadian (`"h3b 2y5"` -> `"h3b2y5"`) & Dutch (`"1012 js"` -> `"1012js"`)
        // fine unit postcodes: emit compact form as exact co-emit before verbatim so both
        // `router.txg` and the target shard resolve the exact unit postcode directly.
        if sub.len == 2 {
            if let Some(glued) = spaced_fine_postcode_glued(&sub.text) {
                push_lk(glued, 1.0, true, true);
            }
        }

        // 1b. Verbatim exact subsequence.
        push_lk(sub.text.clone(), 1.0, true, false);

        // 2. Lean pure-TEXSPACE input normalizations (postal spacing, cardinal->ordinal streets,
        //    user-typed roadway qualifiers like `svrd wb`, short international abbreviations,
        //    single canonical transit base, Germanic/compound word splits). All route/highway/
        //    ordinal/transit/corridor aliases live in the `.txg` `ATTR` index at pack time.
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

        // 5. Non-Latin romanization variants.
        if !sub.text.is_ascii() {
            for rom in romanize_to_latin_variants(&sub.text) {
                let rn = normalize_attribute(&rom);
                push_lk(rn, 0.95, false, true);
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
    out
}

pub(super) type RoutedShardList = Vec<(String, Option<u32>)>;

pub(super) fn route_query_shards(
    router_path: &str,
    router: &RouterRoot,
    cache: &mut TxgCache,
    tokens: &[String],
    spans: &[SpanCandidate],
    focus_pt: Option<(f64, f64)>,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RoutedShardList>> {
    let is_admin_prominence_span = |sc: &SpanCandidate| -> bool {
        (1..=5).contains(&sc.len)
            && sc.raw_norm.len() >= 2
            && !sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
            && !texspace_text::is_stopword(&sc.raw_norm)
            && !sc
                .raw_norm
                .split_whitespace()
                .last()
                .is_some_and(is_bare_street_affix)
    };

    let n = router.shards.len();
    let is_v3 = router.version >= 3;

    // TXR3 Boot-Resident 0-RTT Fast Path!
    // Uses `postal_prefixes` + `top_admins` already inside `RouterRoot` (0 extra HTTP/disk fetches!).
    if is_v3 && (!router.top_admins.is_empty() || !router.postal_prefixes.is_empty()) {
        // Case A: Multi-token query with an unambiguous 3-char postal prefix AND a boot-resident
        // major city/state/country agreeing on 1..=2 shards -> 0 extra router RTTs!
        // Scan right-to-left so trailing ZIP/postcodes win over 5-digit leading house numbers
        // (e.g. `"12836 E US 290 ... TX 78653"`), and skip split hyphenated postcodes
        // (`"02674-070"` Brazil / `"100-0001"` Japan) whose 3-char prefix may belong to another country.
        let mut postal_sids: Option<Vec<u16>> = None;
        for sc in spans.iter().rev() {
            if sc.len == 1 {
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
                let is_pc = is_5digit
                    || ((5..=7).contains(&s.len())
                        && s.bytes().all(|b| b.is_ascii_alphanumeric())
                        && s.bytes().any(|b| b.is_ascii_digit())
                        && s.bytes().any(|b| b.is_ascii_alphabetic()));
                if is_pc && s.len() >= 3 {
                    if let Some(sids) = router.find_postal_prefix(&s[..3]) {
                        postal_sids = Some(sids.to_vec());
                        break;
                    }
                }
            }
        }
        if let Some(psids) = postal_sids {
            let mut agreed: Vec<u16> = Vec::new();
            let mut boot_span_hits: Vec<&[RouterAdminRow]> = Vec::new();
            for sc in spans {
                if sc.len <= 3 && is_admin_prominence_span(sc) {
                    let rows = router.find_boot_admins(&sc.raw_norm);
                    if !rows.is_empty() {
                        for row in rows {
                            if psids.contains(&row.shard_idx) && !agreed.contains(&row.shard_idx) {
                                agreed.push(row.shard_idx);
                            }
                        }
                        boot_span_hits.push(rows);
                    }
                }
            }
            // Consistency guard: never short-circuit if a prominent country/region/major-city
            // in the query contradicts `agreed` (lives exclusively on disjoint shards).
            let has_contradiction = boot_span_hits.iter().any(|rows| {
                let is_prominent = rows
                    .iter()
                    .any(|r| r.layer <= 1 || (r.layer <= 3 && r.pop_q8 >= 185));
                is_prominent && !rows.iter().any(|r| agreed.contains(&r.shard_idx))
            });
            if !agreed.is_empty() && agreed.len() <= 2 && !has_contradiction {
                let mut out: Vec<(String, Option<u32>)> = agreed
                    .into_iter()
                    .filter_map(|sid| router.shards.get(sid as usize))
                    .map(|s| (s.rel_path.clone(), Some(s.shard_root_end)))
                    .collect();
                if let Some((la, lo)) = focus_pt {
                    if let Some(s) = pick_shard_for_point(&router.shards, la, lo) {
                        if !out.iter().any(|(p, _)| p == &s.rel_path) && out.len() < 2 {
                            // Only include focus shard if it also matches the postal prefix.
                            if let Some(fidx) =
                                router.shards.iter().position(|x| x.rel_path == s.rel_path)
                            {
                                if psids.contains(&(fidx as u16)) {
                                    out.push((s.rel_path.clone(), Some(s.shard_root_end)));
                                }
                            }
                        }
                    }
                }
                if !out.is_empty() {
                    return Ok(Some(out));
                }
            }
        }

        // Case B: Standalone major country/region/city (`"France"`, `"Paris"`, `"London"`,
        // `"San Francisco"`) present in `router.top_admins` with high prominence (`pop_q8 >= 200`)
        // -> 0 extra router RTTs! Deduplicates overlapping shard borders (< 150 km from centroid)
        // so `"paris"` opens ONLY `fr_idf` (never dragging in `fr_north`'s 1.5 MB polygons),
        // while preserving distinct homonyms (> 150 km apart) and nearby `focus_pt` matches.
        if tokens.len() <= 3 {
            if let Some(full_sc) = spans
                .iter()
                .find(|sc| sc.len == tokens.len() && is_admin_prominence_span(sc))
            {
                let hits = router.find_boot_admins(&full_sc.raw_norm);
                if let Some(best) = hits.first() {
                    let allow_boot = if focus_pt.is_none() {
                        best.pop_q8 >= 200 && best.layer <= 3
                    } else {
                        // With visitor GeoIP focus active, still take the 0-RTT boot fast path for
                        // major global countries/states/capitals (`pop_q8 >= 225`) — e.g. `"paris"`,
                        // `"london"`, `"tokyo"`, `"new york"`, `"france"`, `"california"` — unless
                        // there is a local homonym near `focus_pt`.
                        best.pop_q8 >= 225 && best.layer <= 3
                    };
                    if allow_boot {
                        let mut cands: Vec<u16> = Vec::new();
                        let mut cand_pts: Vec<(f64, f64)> = Vec::new();
                        if let Some(cs) = pick_shard_for_point(&router.shards, best.lat, best.lon) {
                            if let Some(ci) =
                                router.shards.iter().position(|x| x.rel_path == cs.rel_path)
                            {
                                if hits.iter().any(|h| h.shard_idx == ci as u16) {
                                    cands.push(ci as u16);
                                    cand_pts.push((best.lat, best.lon));
                                }
                            }
                        }
                        for h in hits {
                            if h.pop_q8 + 12 >= best.pop_q8 && !cands.contains(&h.shard_idx) {
                                let dup_border = cand_pts.iter().any(|&(la, lo)| {
                                    haversine_meters(h.lat, h.lon, la, lo) < 150_000.0
                                });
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
                            // If a boot admin homonym sits within 250 km of the visitor's focus
                            // (e.g. searching `"paris"` from near Paris, TX or `"london"` from
                            // London, ON), include its shard too so local preference works.
                            for h in hits {
                                if !cands.contains(&h.shard_idx)
                                    && haversine_meters(h.lat, h.lon, fla, flo) <= 250_000.0
                                {
                                    cands.push(h.shard_idx);
                                    break;
                                }
                            }
                            // Never short-circuit a focused query on a non-country `boot_admin`
                            // unless the visitor's own focus shard is already included (prevents
                            // `"Washington"` / `"Lincoln"` / `"Victoria"` streets or local homonyms
                            // in the focus metro from being locked out by a distant capital!).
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
                                .filter_map(|sid| router.shards.get(sid as usize))
                                .map(|s| (s.rel_path.clone(), Some(s.shard_root_end)))
                                .collect();
                            return Ok(Some(out));
                        }
                    }
                }
            }
        }
    }

    let mut needed: Vec<BlockRef> = Vec::new();
    let mut needed_admin: Vec<BlockRef> = Vec::new();
    let skip_router_long_span = |sc: &SpanCandidate| -> bool {
        if sc.len < 4 {
            return false;
        }
        // Long 4+ token spans that start with a house number or contain a 5-digit ZIP never exist
        // as monolithic `router.txg` attribute keys (e.g. `"10 downing street london"`).
        let first_is_hn = tokens
            .get(sc.start)
            .is_some_and(|t| !t.is_empty() && t.len() <= 5 && t.bytes().all(|b| b.is_ascii_digit()));
        let has_zip = (sc.start..(sc.start + sc.len).min(tokens.len())).any(|idx| {
            let t = &tokens[idx];
            t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit())
        });
        first_is_hn || has_zip
    };
    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
            || skip_router_long_span(sc)
        {
            continue;
        }
        // In router.txg, only look up primary verbatim + structural exact/co-emit aliases.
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
        // On TXR2, piggyback `router.txg` global ADMIN prominence blocks in the exact same RTT.
        // On TXR3, skip eager ADMIN leaf fetches! Inline `AttrShardRow.top_shards` + boot `top_admins`
        // already provide prominence with 0 extra HTTP ranges (saving 15-20 blocks / 350-600 KiB!).
        if !is_v3 && is_admin_prominence_span(sc) {
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if !needed_admin.contains(&f.block) {
                    needed_admin.push(f.block);
                }
            }
        }
    }
    let mut block_map: HashMap<u64, std::sync::Arc<Vec<AttrShardRow>>> = HashMap::new();
    for bref in needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    let mut admin_block_map: HashMap<u64, std::sync::Arc<Vec<RouterAdminRow>>> = HashMap::new();
    for bref in needed_admin {
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, bref, missing)?
        {
            admin_block_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    let lookup_exact_row = |key: &str,
                            bmap: &HashMap<u64, std::sync::Arc<Vec<AttrShardRow>>>|
     -> Option<AttrShardRow> {
        let f = router.find_attr_block(key)?;
        let rows = bmap.get(&f.block.offset)?;
        let idx = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(key)).ok()?;
        Some(rows[idx].clone())
    };
    let lookup_exact =
        |key: &str, bmap: &HashMap<u64, std::sync::Arc<Vec<AttrShardRow>>>| -> Option<ShardSet> {
            lookup_exact_row(key, bmap).map(|r| r.shard_set)
        };
    type TopShards = Vec<(u16, u8)>;
    type FuzzyAttrHit = (ShardSet, TopShards, String, usize, u64);
    type FuzzyAttrCand = (ShardSet, TopShards, String, usize, f64, u64);
    type ResolvedAttrHit = (ShardSet, TopShards, String, bool);
    let lookup_in_blocks_fuzzy =
        |key: &str, bmap: &HashMap<u64, std::sync::Arc<Vec<AttrShardRow>>>| -> Option<FuzzyAttrHit> {
            if !is_fuzzy_eligible(key) {
                return None;
            }
            let mut blocks_to_scan: Vec<BlockRef> = Vec::with_capacity(3);
            if let Some(f) = router.find_attr_block(key) {
                blocks_to_scan.push(f.block);
            }
            for nf in find_neighbor_str_fences(&router.attr_fences, key) {
                if !blocks_to_scan.contains(&nf.block) {
                    blocks_to_scan.push(nf.block);
                }
            }
            let mut best: Option<FuzzyAttrCand> = None;
            for bref in blocks_to_scan {
                let Some(rows) = bmap.get(&bref.offset) else {
                    continue;
                };
                if let Some((idx, dist, score, w)) = fuzzy_find_in_sorted_rows_weighted(
                    rows,
                    key,
                    |r| r.attr_norm.as_str(),
                    |r| r.shard_set.len() as u64,
                ) {
                    let better = match &best {
                        None => true,
                        Some((_, _, _, bdist, bscore, bw)) => {
                            dist < *bdist
                                || (dist == *bdist && (w > *bw || (w == *bw && score > *bscore)))
                        }
                    };
                    if better {
                        best = Some((
                            rows[idx].shard_set.clone(),
                            rows[idx].top_shards.clone(),
                            rows[idx].attr_norm.clone(),
                            dist,
                            score,
                            w,
                        ));
                    }
                }
            }
            best.map(|(ss, ts, norm, dist, _, w)| (ss, ts, norm, dist, w))
        };

    // Compute bitmask of query tokens already covered by an exact ATTR hit so we NEVER trigger
    // extra neighbor/transposition RTTs for unmatched cross-boundary spans like `"street london"`
    // when `"downing st"` and `"london"` already matched verbatim!
    let mut exact_covered_mask = 0u64;
    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
            continue;
        }
        if sc
            .lookups
            .iter()
            .any(|(lk, _, _, _)| lookup_exact(lk, &block_map).is_some())
        {
            exact_covered_mask |= sc.mask;
        }
    }

    // Fallback probe for typos crossing an alphabetical block boundary (`"mision st"` vs `"mission st"`,
    // `"califronia"` vs `"california"`, `"philidelphia"` vs `"philadelphia"`) OR leading-char
    // transpositions (`"lnodon"` -> `"london"`) OR standalone obscure-village typo (`"san fransisco"`).
    let mut trans_needed: Vec<BlockRef> = Vec::new();
    let mut trans_admin_needed: Vec<BlockRef> = Vec::new();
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
            .find_map(|(lk, _, _, _)| lookup_exact(lk, &block_map));
        let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
        let exact_max_admin_pop: u8 = if sc.len == tokens.len() && is_admin_prominence_span(sc) {
            let boot_pop = router
                .find_boot_admins(&sc.raw_norm)
                .iter()
                .map(|r| r.pop_q8)
                .max()
                .unwrap_or(0);
            let inline_pop = lookup_exact_row(&sc.raw_norm, &block_map)
                .and_then(|r| r.top_shards.first().map(|&(_, p)| p))
                .unwrap_or(0);
            let blk_pop = admin_block_map
                .values()
                .flat_map(|rows| rows.iter())
                .filter(|r| r.name_norm == sc.raw_norm)
                .map(|r| r.pop_q8)
                .max()
                .unwrap_or(0);
            boot_pop.max(inline_pop).max(blk_pop)
        } else {
            255
        };
        let obscure_standalone = sc.len == tokens.len()
            && exact_mask.is_some()
            && exact_max_admin_pop < 175;
        if (exact_mask.is_none() && has_uncovered_tok) || obscure_standalone {
            // Pull adjacent alphabetical neighbor blocks so cross-fence typos always resolve.
            for nf in find_neighbor_str_fences(&router.attr_fences, &sc.raw_norm) {
                if !block_map.contains_key(&nf.block.offset) && !trans_needed.contains(&nf.block) {
                    trans_needed.push(nf.block);
                }
            }
            if is_admin_prominence_span(sc) {
                for af in find_neighbor_str_fences(&router.admin_fences, &sc.raw_norm) {
                    if !admin_block_map.contains_key(&af.block.offset)
                        && !trans_admin_needed.contains(&af.block)
                    {
                        trans_admin_needed.push(af.block);
                    }
                }
                // For standalone place queries (`"san fransisco"`), dense prefixes like `"san francisco ..."`
                // can span 2–4 tiny `ADMIN` blocks before the typo's alphabetical fence; probe up to 4
                // preceding blocks sharing the same 3-char prefix in the exact same parallel RTT.
                if sc.len == tokens.len() && sc.raw_norm.chars().count() >= 5 {
                    let pref3: String = sc.raw_norm.chars().take(3).collect();
                    let pos = router
                        .admin_fences
                        .partition_point(|f| f.first_key.as_str() <= sc.raw_norm.as_str());
                    let cur = pos.saturating_sub(1);
                    let start = cur.saturating_sub(4);
                    for af in &router.admin_fences[start..=cur.min(router.admin_fences.len().saturating_sub(1))] {
                        if af.first_key.starts_with(&pref3)
                            && !admin_block_map.contains_key(&af.block.offset)
                            && !trans_admin_needed.contains(&af.block)
                        {
                            trans_admin_needed.push(af.block);
                        }
                    }
                }
            }
            if exact_mask.is_none() && lookup_in_blocks_fuzzy(&sc.raw_norm, &block_map).is_none() {
                for tv in early_transposition_variants(&sc.raw_norm) {
                    if let Some(f) = router.find_attr_block(&tv) {
                        if !block_map.contains_key(&f.block.offset)
                            && !trans_needed.contains(&f.block)
                        {
                            trans_needed.push(f.block);
                        }
                    }
                    if is_admin_prominence_span(sc) {
                        for af in router.find_admin_prefix_blocks(&tv, 2) {
                            if !admin_block_map.contains_key(&af.block.offset)
                                && !trans_admin_needed.contains(&af.block)
                            {
                                trans_admin_needed.push(af.block);
                            }
                        }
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
        return Ok(None);
    }

    // Ensure `ADMIN` prominence blocks exist for any fuzzy-resolved admin span (e.g.
    // `"san fransisco"` -> `"san francisco"` may be >1 block away in the dense `router.admin_fences`).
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
            .find_map(|(lk, _, _, _)| lookup_exact(lk, &block_map));
        let need_fuzzy_admin = (exact_mask.is_none() && (sc.mask & !exact_covered_mask) != 0)
            || (sc.len == tokens.len() && exact_mask.as_ref().is_some_and(|m| m.len() <= 2));
        if need_fuzzy_admin {
            if let Some((_, _, fmk, _, _)) = lookup_in_blocks_fuzzy(&sc.raw_norm, &block_map) {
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
    if !missing.is_empty() {
        return Ok(None);
    }

    let lookup_mask = |key: &str| -> Option<ShardSet> { lookup_exact(key, &block_map) };

    // Identify tokens covered by a matched 2-token street phrase (`"baker st"`) so incidental
    // 1-token town collisions (`"baker"`) are down-weighted.
    let mut street_phrase_mask = 0u64;
    for sc in spans {
        if sc.len != 2 {
            continue;
        }
        let ends_street = sc
            .raw_norm
            .split_whitespace()
            .last()
            .is_some_and(is_bare_street_affix);
        if !ends_street {
            continue;
        }
        if sc.lookups.iter().any(|(lk, _, _, _)| lookup_mask(lk).is_some()) {
            street_phrase_mask |= sc.mask;
        }
    }

    let mut shard_masks: Vec<u64> = vec![0u64; n];
    let mut shard_weight: Vec<f64> = vec![0.0; n];
    let mut shard_has_postal: Vec<bool> = vec![false; n];
    let mut shard_has_prom: Vec<bool> = vec![false; n];
    let mut seen_routed_texts: HashSet<String> = HashSet::with_capacity(spans.len());
    let mut standalone_center_sid: Option<usize> = None;

    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
            continue;
        }
        if !seen_routed_texts.insert(sc.raw_norm.clone()) {
            continue;
        }

        let is_postal_sub = (sc.len == 1
            && (is_international_postal_token(&sc.raw_norm)
                || (sc.raw_norm.len() == 4
                    && sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
                    && sc.start > 0)))
            || (sc.len == 2
                && sc.raw_norm.len() >= 6
                && sc
                    .raw_norm
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sc.raw_norm.bytes().any(|b| b.is_ascii_digit())
                && is_international_postal_token(&sc.raw_norm.replace(' ', "")));

        let exact_pair = sc.lookups.iter().find_map(|(lk, _, _, _)| {
            lookup_exact_row(lk, &block_map).map(|r| (r.shard_set, r.top_shards, lk.clone(), false))
        });
        let fuzzy_pair = if sc.len <= 3 {
            lookup_in_blocks_fuzzy(&sc.raw_norm, &block_map).or_else(|| {
                if sc.len <= 2 && exact_pair.is_none() {
                    early_transposition_variants(&sc.raw_norm)
                        .into_iter()
                        .find_map(|tv| {
                            lookup_exact_row(&tv, &block_map)
                                .map(|r| {
                                    let cnt = r.shard_set.len() as u64;
                                    (r.shard_set, r.top_shards, tv.clone(), 1usize, cnt)
                                })
                                .or_else(|| lookup_in_blocks_fuzzy(&tv, &block_map))
                        })
                } else {
                    None
                }
            })
        } else {
            None
        };
        // Standalone obscure-village typo guard (`"san fransisco"` matches a 1-shard Ecuador village
        // verbatim while `"san francisco"` is 1 edit away across many shards with 100x prominence!):
        // union the fuzzy major city shards so both compete cleanly in the ranker!
        let resolved_pair: Option<ResolvedAttrHit> =
            match (exact_pair, fuzzy_pair) {
                (Some((mut ess, _ets, _emk, _)), Some((fss, fts, fmk, 1, fw)))
                    if sc.len == tokens.len() && ess.len() <= 2 && fw >= 3 =>
                {
                    ess.union_with(&fss);
                    Some((ess, fts, fmk, true))
                }
                (Some((ess, ets, emk, _)), _) => Some((ess, ets, emk, false)),
                (None, Some((fss, fts, fmk, _, _))) if (sc.mask & !exact_covered_mask) != 0 => {
                    Some((fss, fts, fmk, true))
                }
                _ => None,
            };
        let Some((ss, inline_top_shards, matched_key, is_fuzzy_match)) = resolved_pair else {
            continue;
        };
        let shard_cnt = ss.len().max(1) as f64;
        let subspan_factor = if sc.len == 1 && (sc.mask & street_phrase_mask) == sc.mask {
            0.15
        } else if is_fuzzy_match {
            0.85
        } else {
            1.0
        };
        let base_w = (sc.len as f64).min(2.0) / shard_cnt;
        let weight = if is_postal_sub {
            base_w.max(0.55) * subspan_factor
        } else {
            base_w * subspan_factor
        };

        for bit in ss.iter() {
            let bit = bit as usize;
            if bit < n {
                shard_masks[bit] |= sc.mask;
                shard_weight[bit] += weight;
                if is_postal_sub {
                    shard_has_postal[bit] = true;
                }
            }
        }

        // Global admin prominence tiebreak: uses TXR3 inline `top_shards` + boot `top_admins`
        // (0 extra RTTs!) OR TXR2 `router.txg` `ADMIN` leaf blocks!
        if shard_cnt > 1.0 && is_admin_prominence_span(sc) {
            let is_standalone_span = sc.len == tokens.len();
            let mut best_by_shard: BTreeMap<usize, (u8, u8, f64, f64)> = BTreeMap::new();
            for r in router.find_boot_admins(&matched_key) {
                let sid = r.shard_idx as usize;
                if sid < n && ss.contains(r.shard_idx) {
                    best_by_shard
                        .entry(sid)
                        .and_modify(|e| {
                            if r.pop_q8 > e.0 || (r.pop_q8 == e.0 && r.layer < e.1) {
                                *e = (r.pop_q8, r.layer, r.lat, r.lon);
                            }
                        })
                        .or_insert((r.pop_q8, r.layer, r.lat, r.lon));
                }
            }
            for f in router.find_admin_prefix_blocks(&matched_key, 2) {
                if let Some(rows) = admin_block_map.get(&f.block.offset) {
                    for r in rows.iter() {
                        if r.name_norm == matched_key {
                            let sid = r.shard_idx as usize;
                            if sid < n && ss.contains(r.shard_idx) {
                                best_by_shard
                                    .entry(sid)
                                    .and_modify(|e| {
                                        if r.pop_q8 > e.0 || (r.pop_q8 == e.0 && r.layer < e.1) {
                                            *e = (r.pop_q8, r.layer, r.lat, r.lon);
                                        }
                                    })
                                    .or_insert((r.pop_q8, r.layer, r.lat, r.lon));
                            }
                        }
                    }
                }
            }
            if best_by_shard.is_empty() && !inline_top_shards.is_empty() {
                for &(sid_u16, pop_u8) in &inline_top_shards {
                    let sid = sid_u16 as usize;
                    if sid < n && ss.contains(sid_u16) {
                        let p = (pop_u8 as f64) / 255.0;
                        let mult = if is_standalone_span { 1.4 } else { 1.15 };
                        shard_weight[sid] += p * p * 2.20 * mult * subspan_factor;
                        if pop_u8 >= 155 {
                            shard_has_prom[sid] = true;
                        }
                    }
                }
            } else if !best_by_shard.is_empty() {
                let mut top: Vec<(usize, u8, u8, f64, f64)> = best_by_shard
                    .iter()
                    .map(|(&sid, &(pop, lyr, la, lo))| (sid, pop, lyr, la, lo))
                    .collect();
                top.sort_by(|a, b| {
                    b.1.cmp(&a.1)
                        .then_with(|| a.2.cmp(&b.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                let total_admin_shards = top.len();
                let top_pop = top[0].1;
                let top_layer = top[0].2;
                let center_sid = if (is_standalone_span
                    && (top[0].2 <= 3 || top[0].2 == 8 || top[0].2 == 10))
                    || (!is_standalone_span && top[0].1 >= 190 && top[0].2 <= 3 && total_admin_shards <= 8)
                {
                    pick_shard_for_point(&router.shards, top[0].3, top[0].4)
                        .and_then(|s| router.shards.iter().position(|x| x.rel_path == s.rel_path))
                } else {
                    None
                };
                top.truncate(6);
                let low_pop = top.last().map(|t| t.1).unwrap_or(0);
                let uniform_country_tie = !is_standalone_span
                    && total_admin_shards > 8
                    && top_pop <= low_pop.saturating_add(6);
                let has_contrast = is_standalone_span
                    || (!uniform_country_tie
                        && (shard_cnt <= 6.0
                            || top_pop > low_pop.saturating_add(6)
                            || total_admin_shards < shard_cnt as usize));
                if has_contrast {
                    for (sid, pop_u8, layer, _, _) in top {
                        let p = (pop_u8 as f64) / 255.0;
                        let layer_mult = if layer <= 3 {
                            if is_standalone_span { 1.4 } else { 1.15 }
                        } else if matches!(layer, 4 | 5 | 8 | 10) && (is_standalone_span || pop_u8 >= 150) {
                            0.90
                        } else {
                            0.45
                        };
                        shard_weight[sid] += p * p * 2.20 * layer_mult * subspan_factor;
                        if pop_u8 >= 155 {
                            shard_has_prom[sid] = true;
                        }
                    }
                    if let Some(csid) = center_sid {
                        if best_by_shard.contains_key(&csid) {
                            shard_weight[csid] += 0.85;
                            if is_standalone_span && top_pop >= 190 && top_layer <= 3 {
                                standalone_center_sid = Some(csid);
                            }
                        }
                    }
                }
            }
        }
    }

    // Co-occurrence boost: a shard matching BOTH a postal code AND >= 1 other token gets +1.25.
    for i in 0..n {
        if shard_has_postal[i] && shard_masks[i].count_ones() >= 2 {
            shard_weight[i] += 1.25;
        }
    }

    // Standalone major-city/region typo rescue via `router.txg` `ADMIN` blocks (50x denser than
    // `ATTR`, so `"san fransisco"` finds `"san francisco"` even when hundreds of `"san francisco de ..."`
    // streets sit between them in `ATTR` blocks — 0 extra HTTP requests!).
    if tokens.len() <= 3 {
        if let Some(full_sc) = spans
            .iter()
            .find(|sc| sc.len == tokens.len() && is_admin_prominence_span(sc) && is_fuzzy_eligible(&sc.raw_norm))
        {
            let exact_max_pop: u8 = admin_block_map
                .values()
                .flat_map(|rows| rows.iter())
                .filter(|r| r.name_norm == full_sc.raw_norm)
                .map(|r| r.pop_q8)
                .max()
                .unwrap_or(0);
            if exact_max_pop < 175 {
                let mut best_admin: Option<(RouterAdminRow, usize, f64)> = None;
                for rows in admin_block_map.values() {
                    if let Some((idx, dist, score, pop)) = fuzzy_find_in_sorted_rows_weighted(
                        rows,
                        &full_sc.raw_norm,
                        |r| r.name_norm.as_str(),
                        |r| r.pop_q8 as u64,
                    ) {
                        if pop >= 175 && pop >= (exact_max_pop as u64) + 20 {
                            let cand = &rows[idx];
                            let better = match &best_admin {
                                None => true,
                                Some((ba, bd, bs)) => {
                                    dist < *bd
                                        || (dist == *bd
                                            && (cand.pop_q8 > ba.pop_q8
                                                || (cand.pop_q8 == ba.pop_q8 && score > *bs)))
                                }
                            };
                            if better {
                                best_admin = Some((cand.clone(), dist, score));
                            }
                        }
                    }
                }
                if let Some((row, _, _)) = best_admin {
                    let sid = row.shard_idx as usize;
                    if sid < n {
                        shard_masks[sid] |= full_sc.mask;
                        let p = (row.pop_q8 as f64) / 255.0;
                        shard_weight[sid] += 3.5 + p * p * 3.0;
                    }
                }
            }
        }
    }

    let mut ranked: Vec<(usize, u32, f64)> = (0..n)
        .filter(|&i| shard_masks[i] != 0)
        .map(|i| {
            let cov = shard_masks[i].count_ones();
            let prox = focus_pt
                .map(|(la, lo)| {
                    let d_km = dist_to_shard_bbox_km(la, lo, &router.shards[i]);
                    2.5 / (1.0 + d_km / 60.0)
                })
                .unwrap_or(0.0);
            (i, cov, shard_weight[i] + prox)
        })
        .collect();
    let score_of = |r: &(usize, u32, f64)| (r.1 as f64) * 1.15 + r.2;
    // Rank by weighted score + coverage together so a single lucky noisy POI on another continent
    // cannot beat a shard with matching postcode + city + country!
    ranked.sort_by(|a, b| {
        let sa = score_of(a);
        let sb = score_of(b);
        sb.total_cmp(&sa)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let is_dominant_standalone_admin = standalone_center_sid.is_some_and(|csid| {
        ranked.len() >= 2
            && ranked[0].0 == csid
            && ranked[0].1 >= ranked[1].1
            && score_of(&ranked[0]) - score_of(&ranked[1]) >= 0.70
    });
    let any_postal_shard = ranked.iter().any(|&(i, _, _)| shard_has_postal[i]);
    let top_has_postal = ranked
        .first()
        .is_some_and(|&(i, _, _)| shard_has_postal[i]);
    let runner_up_prom = ranked.get(1).is_some_and(|r1| {
        shard_has_prom[r1.0]
            && r1.1 + 1 >= ranked[0].1
            && score_of(r1) + 1.8 >= score_of(&ranked[0])
    });
    let take_n = if (ranked.len() >= 2
        && ranked[0].1 > ranked[1].1
        && ranked[0].2 >= ranked[1].2
        && !runner_up_prom
        && (!any_postal_shard || top_has_postal))
        || is_dominant_standalone_admin
    {
        1
    } else if ranked.len() >= 3
        && ranked[2].1 >= ranked[0].1
        && score_of(&ranked[0]) - score_of(&ranked[2]) < 1.0
    {
        3
    } else {
        ranked.len().min(2)
    };
    let max_cov = ranked.iter().map(|r| r.1).max().unwrap_or(0);
    let mut out: Vec<(String, Option<u32>)> = ranked
        .iter()
        .take(take_n)
        .map(|&(i, _, _)| {
            let s = &router.shards[i];
            (s.rel_path.clone(), Some(s.shard_root_end))
        })
        .collect();
    // Never let an incidental street-name coincidence on a non-postal shard lock out the shard
    // carrying the query's actual postal code (e.g. typo `"Rue du Carroussel, 38870 Saint-Siméon"`).
    if any_postal_shard && !top_has_postal {
        if let Some(&(pi, _, _)) = ranked.iter().find(|&&(i, _, _)| shard_has_postal[i]) {
            let ps = &router.shards[pi];
            if !out.iter().any(|(p, _)| p == &ps.rel_path) {
                out.push((ps.rel_path.clone(), Some(ps.shard_root_end)));
            }
        }
    }

    // When a focus point is provided, ensure enclosing focus shard(s) (up to 2 on overlapping
    // metro borders like NYC/NJ or DC/MD/VA) are eligible if they match within 1 token of `max_cov`.
    if let Some((la, lo)) = focus_pt {
        for s in pick_shards_for_point(&router.shards, la, lo, 2) {
            let already = out.iter().any(|(p, _)| p == &s.rel_path);
            let local_cov = router
                .shards
                .iter()
                .position(|x| x.rel_path == s.rel_path)
                .map(|i| shard_masks[i].count_ones())
                .unwrap_or(0);
            if !already && (out.is_empty() || (local_cov > 0 && local_cov + 1 >= max_cov)) {
                out.push((s.rel_path.clone(), Some(s.shard_root_end)));
            }
        }
    }
    Ok(Some(out))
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
                let da = haversine_meters(lat, lon, 0.5 * (a.min_lat + a.max_lat), 0.5 * (a.min_lon + a.max_lon));
                let db = haversine_meters(lat, lon, 0.5 * (b.min_lat + b.max_lat), 0.5 * (b.min_lon + b.max_lon));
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

