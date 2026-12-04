//! Global shard routing (`router.txg` ATTR + ADMIN prominence) and query span generation.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::Result;
use texspace_spatial::haversine_meters;
use texspace_text::{
    decompound_street_variants, fuzzy_canonicalize_suffix_subseq, is_bare_street_affix,
    is_international_postal_token, normalize_attribute, romanize_to_latin_variants,
    strip_directional_affix,
};
use texspace_text::query_parse::*;

use crate::codec::BlockRef;
use crate::format::*;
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


pub(super) fn build_query_spans(tokens: &[String], unit_mask: u64, paren_mask: u64) -> Vec<SpanCandidate> {
    let subseqs = enumerate_subsequences_with_paren(tokens, 8, unit_mask, paren_mask);
    let mut out = Vec::with_capacity(subseqs.len());
    for sub in subseqs {
        if sub.text.len() < 2 {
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

        // 2. Co-emitted structural street aliases (directional swaps, Romance article drops,
        //    North American highways + NB/SB/EB/WB/SVRD frontage roads, Germanic decompounding).
        //    Keep synthetic divided-highway `eastbound`/`westbound`/`northbound`/`southbound`
        //    aliases below the base highway score when the query did NOT specify `nb`/`sb`/`eb`/`wb`,
        //    so `5145 N FM 620` prefers `North Farm to Market 620` while still resolving
        //    `11300 E US 290 Hwy` -> `East United States Highway 290 Westbound`!
        let query_has_bound = sub.text.split_whitespace().any(|t| {
            matches!(
                t,
                "nb" | "sb" | "eb" | "wb" | "northbound" | "southbound" | "eastbound" | "westbound"
            )
        });
        if sub.len >= 2 {
            for alias in street_coemit_aliases(&sub.text)
                .into_iter()
                .chain(decompound_street_variants(&sub.text))
            {
                let is_synthetic_bound = !query_has_bound
                    && (alias.ends_with(" eastbound")
                        || alias.ends_with(" westbound")
                        || alias.ends_with(" northbound")
                        || alias.ends_with(" southbound"));
                if is_synthetic_bound {
                    push_lk(alias, 0.94, false, true);
                } else {
                    push_lk(alias, 0.99, true, true);
                }
            }
        } else {
            for alias in decompound_street_variants(&sub.text) {
                push_lk(alias, 0.99, true, true);
            }
        }

        // 3. Compound variants (transit station aliases, Lithuanian/intl suffixes, merged/split
        //    compound names, Dutch `2012st` <-> `2012 st`).
        for cand in generate_compound_variants(&sub, false) {
            let coemit = cand.contains("bound")
                || cand.contains("service rd")
                || cand.contains("station");
            push_lk(cand, 0.96, false, coemit);
        }

        // 4. Fuzzy street-suffix canonicalization (`"fell streat"` -> `"fell st"`).
        if let Some(fixed) = fuzzy_canonicalize_suffix_subseq(&sub.text) {
            push_lk(fixed, 0.94, false, false);
        }

        // 5. Stripped directional prefix fallback (`"n mission st"` -> `"mission st"`).
        if let Some(stripped) = strip_directional_affix(&sub.text) {
            push_lk(stripped, 0.92, false, false);
        }

        // 6. Non-Latin romanization variants.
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
        (1..=3).contains(&sc.len)
            && sc.raw_norm.len() >= 2
            && !sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
            && !texspace_text::is_stopword(&sc.raw_norm)
            && !sc
                .raw_norm
                .split_whitespace()
                .last()
                .is_some_and(is_bare_street_affix)
    };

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
        // Piggyback `router.txg` global ADMIN prominence blocks in the exact same parallel RTT.
        if is_admin_prominence_span(sc) {
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if !needed_admin.contains(&f.block) {
                    needed_admin.push(f.block);
                }
            }
        }
    }
    let mut block_map: HashMap<u64, Vec<AttrShardRow>> = HashMap::new();
    for bref in needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    let mut admin_block_map: HashMap<u64, Vec<RouterAdminRow>> = HashMap::new();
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

    let lookup_exact = |key: &str, bmap: &HashMap<u64, Vec<AttrShardRow>>| -> Option<u128> {
        let f = router.find_attr_block(key)?;
        let rows = bmap.get(&f.block.offset)?;
        let idx = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(key)).ok()?;
        Some(rows[idx].shard_mask)
    };
    let lookup_in_blocks_fuzzy =
        |key: &str, bmap: &HashMap<u64, Vec<AttrShardRow>>| -> Option<(u128, String, usize, u64)> {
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
            let mut best: Option<(u128, String, usize, f64, u64)> = None;
            for bref in blocks_to_scan {
                let Some(rows) = bmap.get(&bref.offset) else {
                    continue;
                };
                if let Some((idx, dist, score, w)) = fuzzy_find_in_sorted_rows_weighted(
                    rows,
                    key,
                    |r| r.attr_norm.as_str(),
                    |r| r.shard_mask.count_ones() as u64,
                ) {
                    let better = match &best {
                        None => true,
                        Some((_, _, bdist, bscore, bw)) => {
                            dist < *bdist
                                || (dist == *bdist && (w > *bw || (w == *bw && score > *bscore)))
                        }
                    };
                    if better {
                        best = Some((
                            rows[idx].shard_mask,
                            rows[idx].attr_norm.clone(),
                            dist,
                            score,
                            w,
                        ));
                    }
                }
            }
            best.map(|(sm, norm, dist, _, w)| (sm, norm, dist, w))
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
            admin_block_map
                .values()
                .flat_map(|rows| rows.iter())
                .filter(|r| r.name_norm == sc.raw_norm)
                .map(|r| r.pop_q8)
                .max()
                .unwrap_or(0)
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
            || (sc.len == tokens.len() && exact_mask.is_some_and(|m| m.count_ones() <= 2));
        if need_fuzzy_admin {
            if let Some((_, fmk, _, _)) = lookup_in_blocks_fuzzy(&sc.raw_norm, &block_map) {
                for af in router.find_admin_prefix_blocks(&fmk, 2) {
                    if !admin_block_map.contains_key(&af.block.offset) {
                        if let Some(rows) = cache.get_router_admin_block(
                            router_path,
                            router.compression,
                            af.block,
                            missing,
                        )? {
                            admin_block_map.insert(af.block.offset, rows);
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    let lookup_mask = |key: &str| -> Option<u128> { lookup_exact(key, &block_map) };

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

    let n = router.shards.len();
    let mut shard_masks: Vec<u64> = vec![0u64; n];
    let mut shard_weight: Vec<f64> = vec![0.0; n];
    let mut shard_has_postal: Vec<bool> = vec![false; n];

    for sc in spans {
        if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm) {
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

        let exact_pair = sc
            .lookups
            .iter()
            .find_map(|(lk, _, _, _)| lookup_mask(lk).map(|sm| (sm, lk.clone(), false)));
        let fuzzy_pair = if sc.len <= 3 {
            lookup_in_blocks_fuzzy(&sc.raw_norm, &block_map)
                .map(|(sm, mk, dist, w)| (sm, mk, dist, w))
                .or_else(|| {
                    if sc.len <= 2 && exact_pair.is_none() {
                        early_transposition_variants(&sc.raw_norm)
                            .into_iter()
                            .find_map(|tv| {
                                lookup_exact(&tv, &block_map)
                                    .map(|sm| (sm, tv.clone(), 1usize, sm.count_ones() as u64))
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
        let resolved_pair: Option<(u128, String, bool)> = match (exact_pair, fuzzy_pair) {
            (Some((esm, _emk, _)), Some((fsm, fmk, 1, fw)))
                if sc.len == tokens.len() && esm.count_ones() <= 2 && fw >= 3 =>
            {
                Some((esm | fsm, fmk, true))
            }
            (Some((esm, emk, _)), _) => Some((esm, emk, false)),
            (None, Some((fsm, fmk, _, _))) if (sc.mask & !exact_covered_mask) != 0 => {
                Some((fsm, fmk, true))
            }
            _ => None,
        };
        let Some((sm, matched_key, is_fuzzy_match)) = resolved_pair else {
            continue;
        };
        let shard_cnt = sm.count_ones().max(1) as f64;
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

        let mut m = sm;
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            if bit < n {
                shard_masks[bit] |= sc.mask;
                shard_weight[bit] += weight;
                if is_postal_sub {
                    shard_has_postal[bit] = true;
                }
            }
            m &= m - 1;
        }

        // Global admin prominence tiebreak from `router.txg` `ADMIN` rows (mirrors SQLite Router v3
        // `top_shards` prominence weighting): only fires when `pop_q8` genuinely differentiates shards
        // (never on uniform country-wide ties like `"united states"` inside a multi-token address).
        // When the entire query IS a standalone country/region/city (`sc.len == tokens.len()`),
        // always use admin prominence + centroid-shard selection so `"France"` / `"California"` /
        // `"Canada"` route directly to their own shard instead of an alphabetical street collision.
        if shard_cnt > 1.0 && is_admin_prominence_span(sc) {
            let is_standalone_span = sc.len == tokens.len();
            let mut best_by_shard: BTreeMap<usize, (u8, u8, f64, f64)> = BTreeMap::new();
            for f in router.find_admin_prefix_blocks(&matched_key, 2) {
                if let Some(rows) = admin_block_map.get(&f.block.offset) {
                    for r in rows {
                        if r.name_norm == matched_key {
                            let sid = r.shard_idx as usize;
                            if sid < n && (sm & (1u128 << sid)) != 0 {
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
            if !best_by_shard.is_empty() {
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
                let center_sid = if (is_standalone_span && (top[0].2 <= 3 || top[0].2 == 10))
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
                        } else {
                            0.45
                        };
                        shard_weight[sid] += p * p * 2.20 * layer_mult * subspan_factor;
                    }
                    if let Some(csid) = center_sid {
                        if best_by_shard.contains_key(&csid) {
                            shard_weight[csid] += 0.85;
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
    // Rank by weighted score + coverage together so a single lucky noisy POI on another continent
    // cannot beat a shard with matching postcode + city + country!
    ranked.sort_by(|a, b| {
        let sa = (a.1 as f64) * 1.15 + a.2;
        let sb = (b.1 as f64) * 1.15 + b.2;
        sb.total_cmp(&sa)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    let take_n = if ranked.len() >= 2
        && ranked[0].1 > ranked[1].1
        && ranked[0].2 >= ranked[1].2
    {
        1
    } else if ranked.len() >= 3
        && ranked[2].1 >= ranked[0].1
        && ((ranked[0].1 as f64) * 1.15 + ranked[0].2)
            - ((ranked[2].1 as f64) * 1.15 + ranked[2].2)
            < 1.0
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

    // When a focus point is provided, ensure the enclosing focus shard is eligible if it matches
    // within 1 token of `max_cov` (prevents a single remote token coincidence from locking out
    // the visitor's own shard while avoiding local fan-out on explicit multi-token foreign queries).
    if let Some((la, lo)) = focus_pt {
        if let Some(s) = pick_shard_for_point(&router.shards, la, lo) {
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

