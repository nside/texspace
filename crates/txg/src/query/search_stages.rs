//! Sans-I/O range-fetch pipeline stages (Stages 3-6) and street-rescue helpers for forward search.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use s2rst::s2::CellId;
use strsim::jaro_winkler;
use texspace_spatial::{Footprint, cover_point, haversine_meters};
use texspace_text::{double_metaphone, normalize_attribute};
use texspace_text::query_parse::*;

use crate::codec::{BlockRef, hn_sort_key, s2_cell_l30};
use crate::format::*;
use crate::v3::PoiFence;
use super::cache::TxgCache;
use super::fuzzy::{
    early_transposition_variants, find_neighbor_str_fences, fuzzy_find_in_sorted_rows_weighted,
    is_fuzzy_eligible,
};
use super::house::*;
use super::router::SpanCandidate;
use super::types::*;

pub(super) struct AttrMacroStage {
    pub shard_attr_hits: Vec<Vec<MatchedAmr>>,
    pub shard_macros: Vec<std::sync::Arc<Vec<TxgAdmin>>>,
}

pub(super) struct EntityStage {
    pub shard_entities: Vec<HashMap<u32, TxgEntity>>,
    pub shard_focus_streets: Vec<Vec<TxgEntity>>,
    pub shard_focus_pois: Vec<Vec<TxgEntity>>,
}

pub(super) struct AddrAndLocalStage {
    pub addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>>,
    pub admin_locals_by_shard: Vec<Vec<TxgAdmin>>,
    pub rescued_streets_by_shard: Vec<Vec<RescuedStreet>>,
}

/// Stage 3: Load all candidate `ATTR` leaf blocks + `ADMIN_NAMES` (TXS3) or `ADMIN_MACRO` (TXS2 / bare places).
pub(super) fn stage_load_attrs_and_macros(
    roots: &[(String, std::sync::Arc<ShardRoot>)],
    tokens: &[String],
    unit_mask: u64,
    spans: &[SpanCandidate],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<AttrMacroStage> {
    let mut shard_attr_hits: Vec<Vec<MatchedAmr>> = Vec::with_capacity(roots.len());
    let mut shard_macros: Vec<std::sync::Arc<Vec<TxgAdmin>>> = Vec::with_capacity(roots.len());
    // Bare place/admin queries (`tokens.len() <= 4`, no house number, no street suffix) benefit
    // from full `ADMIN_MACRO` polygon bboxes & elevation; address/street/intersection queries only
    // need `ADMIN_NAMES` (already loaded in the TXS3 `0..shard_root_end` boot probe!).
    let query_joined = tokens.join(" ");
    let need_full_macro_polys = tokens.len() <= 4
        && extract_unmapped_house_numbers(tokens, unit_mask).is_empty()
        && !attr_has_street_suffix(&query_joined);
    let skip_long_span = |sc: &SpanCandidate| -> bool {
        if sc.len < 4 {
            return false;
        }
        let first_is_hn = tokens
            .get(sc.start)
            .is_some_and(|t| !t.is_empty() && t.len() <= 5 && t.bytes().all(|b| b.is_ascii_digit()));
        let has_zip = (sc.start..(sc.start + sc.len).min(tokens.len())).any(|idx| {
            let t = &tokens[idx];
            t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit())
        });
        first_is_hn || has_zip
    };
    for (sp, root) in roots {
        let mut needed_fences: Vec<BlockRef> = Vec::new();
        for sc in spans {
            if skip_long_span(sc) {
                continue;
            }
            for (lk, _, _, _) in &sc.lookups {
                if let Some(f) = find_str_fence(&root.attr_fences, lk) {
                    if !needed_fences.contains(&f.block) {
                        needed_fences.push(f.block);
                    }
                }
            }
        }
        let mut block_map: HashMap<u64, std::sync::Arc<Vec<AttrRow>>> = HashMap::new();
        for bref in needed_fences {
            if let Some(rows) =
                cache.get_shard_attr_block(sp, root.compression, bref, missing)?
            {
                block_map.insert(bref.offset, rows);
            }
        }
        let macros = if root.version >= 3
            && !root.admin_names_block.is_empty()
            && !need_full_macro_polys
        {
            cache
                .get_shard_admin_names(sp, root.compression, root.admin_names_block, missing)?
                .map(|entries| {
                    std::sync::Arc::new(
                        entries
                            .iter()
                            .map(|an| TxgAdmin {
                                s2_cell: 0,
                                layer: an.layer,
                                pop_q8: an.pop_q8,
                                lat: 0.0,
                                lon: 0.0,
                                name: an.name.clone(),
                                geometry: None,
                            })
                            .collect(),
                    )
                })
                .unwrap_or_default()
        } else {
            cache
                .get_shard_admin_block(sp, root.compression, root.macro_admin_block, missing)?
                .unwrap_or_default()
        };
        shard_macros.push(macros);

        let mut matched_amrs: Vec<MatchedAmr> = Vec::new();
        if missing.is_empty() {
            let lookup_row = |key: &str, bmap: &HashMap<u64, std::sync::Arc<Vec<AttrRow>>>| -> Option<AttrRow> {
                let f = find_str_fence(&root.attr_fences, key)?;
                let rows = bmap.get(&f.block.offset)?;
                let idx = rows.binary_search_by(|r| r.norm.as_str().cmp(key)).ok()?;
                Some(rows[idx].clone())
            };
            let lookup_fuzzy =
                |key: &str, bmap: &HashMap<u64, std::sync::Arc<Vec<AttrRow>>>| -> Option<(AttrRow, usize, f64)> {
                    if !is_fuzzy_eligible(key) {
                        return None;
                    }
                    let mut blocks_to_scan: Vec<BlockRef> = Vec::with_capacity(3);
                    if let Some(f) = find_str_fence(&root.attr_fences, key) {
                        blocks_to_scan.push(f.block);
                    }
                    for nf in find_neighbor_str_fences(&root.attr_fences, key) {
                        if !blocks_to_scan.contains(&nf.block) {
                            blocks_to_scan.push(nf.block);
                        }
                    }
                    let mut best: Option<(AttrRow, usize, f64, u64)> = None;
                    for bref in blocks_to_scan {
                        let Some(rows) = bmap.get(&bref.offset) else {
                            continue;
                        };
                        if let Some((idx, dist, score, w)) = fuzzy_find_in_sorted_rows_weighted(
                            rows,
                            key,
                            |r| r.norm.as_str(),
                            |r| r.entity_count as u64,
                        ) {
                            let better = match &best {
                                None => true,
                                Some((_, bdist, bscore, bw)) => {
                                    dist < *bdist
                                        || (dist == *bdist
                                            && (w > *bw || (w == *bw && score > *bscore)))
                                }
                            };
                            if better {
                                best = Some((rows[idx].clone(), dist, score, w));
                            }
                        }
                    }
                    best.map(|(r, dist, score, _)| (r, dist, score))
                };

            // Compute bitmask of query tokens already covered by an exact shard ATTR hit so we
            // never pay an extra neighbor/transposition RTT on clean exact-match addresses!
            let mut exact_covered_mask = 0u64;
            for sc in spans {
                if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                    || skip_long_span(sc)
                {
                    continue;
                }
                if sc
                    .lookups
                    .iter()
                    .any(|(lk, _, _, _)| lookup_row(lk, &block_map).is_some())
                {
                    exact_covered_mask |= sc.mask;
                }
            }

            // Fallback probe for cross-fence typos (`"mision st"` vs `"mission st"`,
            // `"califronia"` vs `"california"`) and early-char transpositions (`"lnodon"`).
            let mut trans_fences: Vec<BlockRef> = Vec::new();
            for sc in spans {
                if sc.len > 2
                    || should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                    || !is_fuzzy_eligible(&sc.raw_norm)
                {
                    continue;
                }
                let exact_row = sc
                    .lookups
                    .iter()
                    .find_map(|(lk, _, _, _)| lookup_row(lk, &block_map));
                let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
                let obscure_standalone = sc.len == tokens.len()
                    && exact_row.as_ref().is_some_and(|r| r.entity_count <= 2);
                if (exact_row.is_none() && has_uncovered_tok) || obscure_standalone {
                    for nf in find_neighbor_str_fences(&root.attr_fences, &sc.raw_norm) {
                        if !block_map.contains_key(&nf.block.offset)
                            && !trans_fences.contains(&nf.block)
                        {
                            trans_fences.push(nf.block);
                        }
                    }
                    if exact_row.is_none() && lookup_fuzzy(&sc.raw_norm, &block_map).is_none() {
                        for tv in early_transposition_variants(&sc.raw_norm) {
                            if let Some(f) = find_str_fence(&root.attr_fences, &tv) {
                                if !block_map.contains_key(&f.block.offset)
                                    && !trans_fences.contains(&f.block)
                                {
                                    trans_fences.push(f.block);
                                }
                            }
                        }
                    }
                }
            }
            for bref in trans_fences {
                if let Some(rows) =
                    cache.get_shard_attr_block(sp, root.compression, bref, missing)?
                {
                    block_map.insert(bref.offset, rows);
                }
            }

            if missing.is_empty() {
                for sc in spans {
                    if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                        || skip_long_span(sc)
                    {
                        continue;
                    }

                    let mut matched_primary = false;
                    let mut matched_fallback = false;
                    let mut seen_norms: Vec<String> = Vec::new();
                    for (lk, text_score, is_exact, is_coemit) in &sc.lookups {
                        if !*is_coemit && (matched_primary || matched_fallback) {
                            continue;
                        }
                        if let Some(row) = lookup_row(lk, &block_map) {
                            if seen_norms.contains(&row.norm) {
                                continue;
                            }
                            seen_norms.push(row.norm.clone());
                            if *is_exact && !*is_coemit {
                                matched_primary = true;
                            } else if !*is_coemit {
                                matched_fallback = true;
                            }
                            matched_amrs.push(MatchedAmr {
                                start: sc.start,
                                len: sc.len,
                                mask: sc.mask,
                                text_score: *text_score,
                                exact: *is_exact,
                                row,
                            });
                        }
                    }

                    // Typo-tolerant fallback in alphabetical `ATTR` blocks (+ neighbor / early transposition)
                    // plus standalone obscure-village typo co-emit (`"san fransisco"` -> `"san francisco"`).
                    let obscure_standalone = sc.len == tokens.len()
                        && matched_amrs
                            .last()
                            .is_some_and(|m| m.mask == sc.mask && m.row.entity_count <= 2);
                    let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
                    if (((!matched_primary && !matched_fallback) && has_uncovered_tok)
                        || obscure_standalone)
                        && sc.len <= 4
                        && is_fuzzy_eligible(&sc.raw_norm)
                    {
                        let fuzzy_hit = lookup_fuzzy(&sc.raw_norm, &block_map)
                            .map(|(r, _, s)| (r, s))
                            .or_else(|| {
                                if !matched_primary && !matched_fallback && sc.len <= 2 {
                                    early_transposition_variants(&sc.raw_norm)
                                        .into_iter()
                                        .find_map(|tv| {
                                            lookup_row(&tv, &block_map)
                                                .map(|r| (r, 0.89))
                                                .or_else(|| {
                                                    lookup_fuzzy(&tv, &block_map)
                                                        .map(|(r, _, s)| (r, s))
                                                })
                                        })
                                } else {
                                    None
                                }
                            });
                        if let Some((row, score)) = fuzzy_hit {
                            let allow = !obscure_standalone || row.entity_count >= 10;
                            if allow && !seen_norms.contains(&row.norm) {
                                matched_amrs.push(MatchedAmr {
                                    start: sc.start,
                                    len: sc.len,
                                    mask: sc.mask,
                                    text_score: score,
                                    exact: false,
                                    row,
                                });
                            }
                        }
                    }
                }
            }
        }
        shard_attr_hits.push(matched_amrs);
    }
    Ok(AttrMacroStage { shard_attr_hits, shard_macros })
}

/// Stage 4: Run TEXSPACE S2 CellUnion DFS per shard and materialize entities per AMR.
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_plan_interps(
    roots: &[(String, std::sync::Arc<ShardRoot>)],
    shard_attr_hits: &[Vec<MatchedAmr>],
    tokens: &[String],
    unit_mask: u64,
    global_query_zip_mask: u64,
    focus_pt: Option<(f64, f64)>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<ShardInterpPlan>> {
    let mut shard_plans: Vec<ShardInterpPlan> = Vec::with_capacity(roots.len());
    for ((sp, root), amrs) in roots.iter().zip(shard_attr_hits.iter()) {
        let all_interps = run_texspace_dfs(amrs, 24);
        let mut interps = all_interps.clone();
        let best_cov = interps.first().map(|i| i.mask.count_ones()).unwrap_or(0);
        if best_cov > 0 {
            let min_cov = if best_cov >= 3 {
                best_cov.saturating_sub(1)
            } else {
                1
            };
            let best_zip_cov = if global_query_zip_mask != 0 {
                interps
                    .iter()
                    .filter(|i| (i.mask & global_query_zip_mask) != 0)
                    .map(|i| i.mask.count_ones())
                    .max()
                    .unwrap_or(0)
            } else {
                0
            };
            let top_has_street = interps.first().is_some_and(|i| {
                i.amr_indices
                    .iter()
                    .any(|&ai| attr_has_street_suffix(&amrs[ai].row.norm))
            });
            interps.retain(|i| {
                let has_street_amr = i
                    .amr_indices
                    .iter()
                    .any(|&ai| attr_has_street_suffix(&amrs[ai].row.norm));
                i.mask.count_ones() >= min_cov
                    || (!top_has_street
                        && has_street_amr
                        && i.mask.count_ones() + 2 >= best_cov)
                    || (best_zip_cov > 0
                        && (i.mask & global_query_zip_mask) != 0
                        && i.mask.count_ones() >= best_zip_cov)
            });
            interps.truncate(10);
        }

        let mut entity_ids: BTreeSet<u32> = BTreeSet::new();
        let mut interp_entities: Vec<(Interp, Vec<Vec<u32>>)> = Vec::new();
        let mut focus_expansion_cells: Vec<u64> = Vec::new();
        let mut focus_expansion_center: Option<(f64, f64)> = None;
        let mut focus_expansion_is_address = false;

        // Materialize an interpretation's AMR postings inside its spatial focus.
        let mut idx_pos = 0usize;
        let mut added_phantom_backups = false;
        while idx_pos < interps.len() {
            let interp = interps[idx_pos].clone();
            idx_pos += 1;
            let focus_ranges = footprint_to_ranges(&interp.focus);
            // When `focus_pt` is provided, ALWAYS probe a tight 6 km / 25 km viewport disk
            // intersected with `interp.focus` BEFORE falling back to full-shard Hilbert order —
            // even when dispersed street S2 cells sum to a small total area (`< 5e-5` sr)!
            let mut local_range_tiers: Vec<Vec<(u64, u64)>> = Vec::new();
            if let Some((fla, flo)) = focus_pt {
                for rad_m in [1_500.0_f64, 6_000.0_f64, 25_000.0_f64] {
                    let cap = cover_point(fla, flo, rad_m, 10);
                    let inter_fp = interp.focus.intersect(&cap);
                    if !inter_fp.is_empty() {
                        local_range_tiers.push(footprint_to_ranges(&inter_fp));
                    }
                }
            }
            let mut per_amr_vecs: Vec<Vec<u32>> = Vec::with_capacity(interp.amr_indices.len());
            let mut all_loaded = true;
            let has_narrow_amr = interp.amr_indices.len() >= 2
                && interp.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });

            for &ai in &interp.amr_indices {
                let row = &amrs[ai].row;
                // Per-AMR load flag so a cache miss on AMR #1 never stalls spilled `POST` block
                // prefetching for AMR #2..N into sequential RTTs!
                let mut amr_loaded = true;
                // Preserve local-first insertion order so `.take(hid_cap)` NEVER evicts
                // high-Hilbert-ID viewport matches in favor of low-Hilbert-ID distant padding!
                let mut hids_ord: Vec<u32> = Vec::new();
                let mut hids_seen: HashSet<u32> = HashSet::new();
                let push_hid = |hid: u32, ord: &mut Vec<u32>, seen: &mut HashSet<u32>| {
                    if seen.insert(hid) {
                        ord.push(hid);
                    }
                };
                match &row.postings {
                    AttrPostings::Inline(pairs) => {
                        for lr in &local_range_tiers {
                            if hids_ord.len() >= 24 {
                                break;
                            }
                            for &(c, hid) in pairs {
                                if cell_overlaps_ranges(c, lr) {
                                    push_hid(hid, &mut hids_ord, &mut hids_seen);
                                }
                            }
                        }
                        if hids_ord.len() < 12 {
                            for &(c, hid) in pairs {
                                if cell_overlaps_ranges(c, &focus_ranges) {
                                    push_hid(hid, &mut hids_ord, &mut hids_seen);
                                    if hids_ord.len() >= 48 {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    AttrPostings::Spilled {
                        first_block,
                        block_count,
                    } => {
                        // Skip pulling spilled postings ONLY for ultra-broad non-street macro-admin
                        // AMRs (`"us"`, `"ca"`, `"california"`, `"france"`) when a narrower AMR is
                        // already in the interpretation — NEVER skip common street names (`"via roma"`,
                        // `"calle mayor"`, `"main st"`, `"hauptstrasse"`), whose `POST` pages filter
                        // tightly by `focus_ranges` in 1 page!
                        let is_ultra_broad = !attr_has_street_suffix(&row.norm)
                            && row.entity_count > 4_000
                            && row.footprint.area_steradians() > 1.0e-3;
                        if !(has_narrow_amr && is_ultra_broad) {
                            let start = *first_block as usize;
                            let end = (start + *block_count as usize).min(root.post_blocks.len());
                            let is_narrow_focus = interp.focus_area_sr < 5.0e-3;
                            let is_street_attr = attr_has_street_suffix(&row.norm);
                            let max_chunks = if is_street_attr && is_narrow_focus {
                                6
                            } else if row.entity_count <= 500 {
                                8
                            } else if row.entity_count <= 4_000 {
                                6
                            } else {
                                3
                            };
                            let mut scan_ranges = |ranges: &[(u64, u64)],
                                                   chunk_cap: usize,
                                                   hid_limit: usize,
                                                   ord_out: &mut Vec<u32>,
                                                   seen_out: &mut HashSet<u32>,
                                                   loaded_flag: &mut bool|
                             -> Result<()> {
                                let mut fetched_chunks = 0usize;
                                for pb in &root.post_blocks[start..end] {
                                    if !block_overlaps_ranges(
                                        pb.first_s2_cell,
                                        pb.last_s2_cell,
                                        ranges,
                                    ) {
                                        continue;
                                    }
                                    fetched_chunks += 1;
                                    if fetched_chunks > chunk_cap {
                                        break;
                                    }
                                    if let Some(pairs) = cache.get_shard_post_block(
                                        sp,
                                        root.compression,
                                        pb.block,
                                        missing,
                                    )? {
                                        for &(c, hid) in pairs.iter() {
                                            if cell_overlaps_ranges(c, ranges) {
                                                if seen_out.insert(hid) {
                                                    ord_out.push(hid);
                                                }
                                                if ord_out.len() >= hid_limit {
                                                    break;
                                                }
                                            }
                                        }
                                    } else {
                                        *loaded_flag = false;
                                    }
                                }
                                Ok(())
                            };

                            for lr in &local_range_tiers {
                                if hids_ord.len() >= 12 {
                                    break;
                                }
                                scan_ranges(
                                    lr,
                                    max_chunks.max(6),
                                    32,
                                    &mut hids_ord,
                                    &mut hids_seen,
                                    &mut amr_loaded,
                                )?;
                            }
                            if hids_ord.len() < 8 && amr_loaded {
                                scan_ranges(
                                    &focus_ranges,
                                    max_chunks,
                                    if is_street_attr && is_narrow_focus { 64 } else { 48 },
                                    &mut hids_ord,
                                    &mut hids_seen,
                                    &mut amr_loaded,
                                )?;
                            }
                        }
                    }
                    AttrPostings::SpilledPages(pages) => {
                        let is_ultra_broad = !attr_has_street_suffix(&row.norm)
                            && row.entity_count > 4_000
                            && row.footprint.area_steradians() > 1.0e-3;
                        if !(has_narrow_amr && is_ultra_broad) {
                            let is_narrow_focus = interp.focus_area_sr < 5.0e-3;
                            let is_street_attr = attr_has_street_suffix(&row.norm);
                            let max_chunks = if is_street_attr && is_narrow_focus {
                                6
                            } else if row.entity_count <= 500 {
                                8
                            } else if row.entity_count <= 4_000 {
                                6
                            } else {
                                3
                            };
                            let mut scan_page_ranges = |ranges: &[(u64, u64)],
                                                        chunk_cap: usize,
                                                        hid_limit: usize,
                                                        ord_out: &mut Vec<u32>,
                                                        seen_out: &mut HashSet<u32>,
                                                        loaded_flag: &mut bool|
                             -> Result<()> {
                                let mut fetched_chunks = 0usize;
                                for p in pages {
                                    if !block_overlaps_ranges(
                                        p.first_s2_cell,
                                        p.last_s2_cell,
                                        ranges,
                                    ) {
                                        continue;
                                    }
                                    fetched_chunks += 1;
                                    if fetched_chunks > chunk_cap {
                                        break;
                                    }
                                    if let Some(lists) = cache.get_shard_post_page(
                                        sp,
                                        root.compression,
                                        p.page,
                                        missing,
                                    )? {
                                        if let Some(pairs) = lists.get(p.sub_idx as usize) {
                                            for &(c, hid) in pairs {
                                                if cell_overlaps_ranges(c, ranges) {
                                                    if seen_out.insert(hid) {
                                                        ord_out.push(hid);
                                                    }
                                                    if ord_out.len() >= hid_limit {
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        *loaded_flag = false;
                                    }
                                }
                                Ok(())
                            };

                            for lr in &local_range_tiers {
                                if hids_ord.len() >= 12 {
                                    break;
                                }
                                scan_page_ranges(
                                    lr,
                                    max_chunks.max(6),
                                    32,
                                    &mut hids_ord,
                                    &mut hids_seen,
                                    &mut amr_loaded,
                                )?;
                            }
                            if hids_ord.len() < 8 && amr_loaded {
                                scan_page_ranges(
                                    &focus_ranges,
                                    max_chunks,
                                    if is_street_attr && is_narrow_focus { 64 } else { 48 },
                                    &mut hids_ord,
                                    &mut hids_seen,
                                    &mut amr_loaded,
                                )?;
                            }
                        }
                    }
                }
                if !amr_loaded {
                    all_loaded = false;
                }
                let hid_cap = if attr_has_street_suffix(&row.norm) && interp.focus_area_sr < 5.0e-3 {
                    64
                } else if has_narrow_amr && row.entity_count > 200 {
                    48
                } else {
                    64
                };
                let vec_hids: Vec<u32> = hids_ord.into_iter().take(hid_cap).collect();
                for &hid in &vec_hids {
                    entity_ids.insert(hid);
                }
                per_amr_vecs.push(vec_hids);
            }

            if all_loaded {
                interp_entities.push((interp, per_amr_vecs));
            }
            // Pure-TEXSPACE phantom-overlap recovery: if we finished the primary interpretations
            // and a street AMR materialized 0 entities inside a tight neighbourhood/suburb overlap
            // (e.g. `10250 Country Club Dr, Mira Loma CA 91752` where `Mira Loma`'s tiny S2 cell
            // overlapped `Country Club Dr`'s coarse cell), also materialize up to 2 wider-focus
            // street interpretations from `all_interps` that drop the tight sub-locality!
            if idx_pos == interps.len() && !added_phantom_backups && best_cov >= 4 {
                added_phantom_backups = true;
                let has_materialized_street = interp_entities.iter().any(|(it, vecs)| {
                    it.amr_indices.iter().zip(vecs.iter()).any(|(&ai, hids)| {
                        !hids.is_empty() && attr_has_street_suffix(&amrs[ai].row.norm)
                    })
                });
                let has_phantom_street = !has_materialized_street
                    && interp_entities.iter().any(|(it, vecs)| {
                        it.amr_indices.iter().zip(vecs.iter()).any(|(&ai, hids)| {
                            hids.is_empty() && attr_has_street_suffix(&amrs[ai].row.norm)
                        })
                    });
                if has_phantom_street {
                    let mut added = 0usize;
                    for cand in &all_interps {
                        if cand.mask.count_ones() + 3 < best_cov {
                            continue;
                        }
                        let cand_has_street = cand
                            .amr_indices
                            .iter()
                            .any(|&ai| attr_has_street_suffix(&amrs[ai].row.norm));
                        if !cand_has_street {
                            continue;
                        }
                        if interps.iter().any(|x| x.amr_indices == cand.amr_indices) {
                            continue;
                        }
                        interps.push(cand.clone());
                        added += 1;
                        if added >= 2 {
                            break;
                        }
                    }
                }
            }
        }

        // TEXSPACE Section 5.5 Focus-Scoped Lazy AMR Expansion: when exact spatial intersections
        // narrow the query to a compact focus and VERIFIED uncovered tokens remain (counting ONLY
        // AMRs that actually materialized >= 1 entity inside focus, never phantom coarsened S2
        // overlaps like `Via Petrarca` inside `Sora`!), scan local Hilbert `ENTS` cells once.
        let verified_mask_of = |it: &Interp, vecs: &[Vec<u32>], exact_streets_only: bool| -> u64 {
            let has_narrow = it.amr_indices.len() >= 2
                && it.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });
            let mut vm = 0u64;
            for (&ai, hids) in it.amr_indices.iter().zip(vecs.iter()) {
                let row = &amrs[ai].row;
                let skipped_broad = has_narrow
                    && !matches!(row.postings, AttrPostings::Inline(_))
                    && !attr_has_street_suffix(&row.norm)
                    && row.entity_count > 4_000
                    && row.footprint.area_steradians() > 1.0e-3;
                if exact_streets_only && !amrs[ai].exact && attr_has_street_suffix(&row.norm) {
                    continue;
                }
                if !hids.is_empty() || skipped_broad {
                    vm |= amrs[ai].mask;
                }
            }
            vm
        };
        let rescue_pair: Option<(&Interp, u64)> = interp_entities
            .iter()
            .filter(|(i, _)| i.focus_area_sr < 2.5e-3 && i.focus.cells().len() <= 32)
            .map(|(i, vecs)| (i, verified_mask_of(i, vecs, true)))
            .find(|&(_, vm)| global_query_zip_mask != 0 && (vm & global_query_zip_mask) != 0)
            .or_else(|| {
                interp_entities
                    .iter()
                    .filter(|(i, _)| i.focus_area_sr < 2.5e-3 && i.focus.cells().len() <= 32)
                    .map(|(i, vecs)| (i, verified_mask_of(i, vecs, true)))
                    .find(|&(_, vm)| vm != 0)
            });
        if let Some((top, top_verified_mask)) = rescue_pair {
            let unmapped_hns = extract_unmapped_house_numbers(tokens, top_verified_mask | unit_mask);
            let max_area = if !unmapped_hns.is_empty() { 2.5e-3 } else { 5.0e-4 };
            let unmatched_words = if top.focus_area_sr < max_area {
                tokens
                    .iter()
                    .enumerate()
                    .filter(|&(i, t)| {
                        i < 64
                            && ((top_verified_mask | unit_mask) & (1u64 << i)) == 0
                            && !unmapped_hns.iter().any(|(hi, _)| *hi == i)
                            && !is_zip_plus4_extension(tokens, i)
                            && !texspace_text::is_stopword(t)
                            && t.chars().any(|c| c.is_alphabetic())
                    })
                    .count()
            } else {
                0
            };
            if unmatched_words > 0 {
                focus_expansion_is_address = !unmapped_hns.is_empty();
                let loc_center = top
                    .amr_indices
                    .iter()
                    .map(|&ai| &amrs[ai])
                    .filter(|a| {
                        (a.mask & top_verified_mask) != 0
                            && !a.row.norm.bytes().all(|b| b.is_ascii_digit())
                            && !attr_has_street_suffix(&a.row.norm)
                            && a.row.footprint.area_steradians() < 1.5e-3
                    })
                    .min_by(|a, b| {
                        a.row
                            .footprint
                            .area_steradians()
                            .total_cmp(&b.row.footprint.area_steradians())
                    })
                    .and_then(|a| a.row.footprint.approx_center());
                let (center, rad_m) = if focus_expansion_is_address {
                    (loc_center.or_else(|| top.focus.approx_center()), 5_500.0)
                } else {
                    (focus_pt.or_else(|| top.focus.approx_center()), 14_000.0)
                };
                focus_expansion_center = center;
                if let Some((la, lo)) = center {
                    for &c in cover_point(la, lo, rad_m, 10).cells() {
                        if !focus_expansion_cells.contains(&c) {
                            focus_expansion_cells.push(c);
                        }
                    }
                }
                for &c in top.focus.cells() {
                    if focus_expansion_cells.len() < 24 && !focus_expansion_cells.contains(&c) {
                        focus_expansion_cells.push(c);
                    }
                }
            }
        }

        shard_plans.push(ShardInterpPlan {
            interp_entities,
            entity_ids: entity_ids.into_iter().collect(),
            focus_expansion_cells,
            focus_expansion_center,
            focus_expansion_is_address,
        });
    }
    Ok(shard_plans)
}

/// Stage 5: Load all needed `ENTS` Hilbert blocks (including Section 5.5 focus expansion blocks)
/// in parallel, AND speculatively prefetch matching `ADDR` + local `ADMIN` blocks (`-1 RTT`).
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_load_entities(
    roots: &[(String, std::sync::Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    shard_attr_hits: &[Vec<MatchedAmr>],
    tokens: &[String],
    unit_mask: u64,
    global_query_zip_mask: u64,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<EntityStage> {
    let mut shard_entities: Vec<HashMap<u32, TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_focus_streets: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_focus_pois: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
    for (si, (plan, (sp, root))) in shard_plans.iter().zip(roots.iter()).enumerate() {
        let mut needed_ent_fences: Vec<EntFence> = Vec::new();
        for &hid in &plan.entity_ids {
            if let Some(ef) = root.find_ent_block_by_id(hid) {
                if !needed_ent_fences
                    .iter()
                    .any(|x| x.block.offset == ef.block.offset)
                {
                    needed_ent_fences.push(ef);
                }
            }
        }
        let use_dedicated_pois = !plan.focus_expansion_is_address
            && !plan.focus_expansion_cells.is_empty()
            && !root.poi_fences.is_empty();
        let mut focus_fences: Vec<EntFence> = Vec::new();
        let mut focus_poi_fences: Vec<PoiFence> = Vec::new();
        if use_dedicated_pois {
            let mut push_pf = |pf: PoiFence| {
                if focus_poi_fences.len() < 32
                    && !focus_poi_fences
                        .iter()
                        .any(|x| x.block.offset == pf.block.offset)
                {
                    focus_poi_fences.push(pf);
                }
            };
            if let Some((cla, clo)) = plan.focus_expansion_center {
                let p_cell = s2_cell_l30(cla, clo);
                for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
                    push_pf(pf);
                }
                for &c in cover_point(cla, clo, 6_000.0, 8).cells() {
                    let cid = CellId(c);
                    for pf in
                        root.find_poi_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 6)
                    {
                        push_pf(pf);
                    }
                }
            }
            for &cell in plan.focus_expansion_cells.iter().take(24) {
                let cid = CellId(cell);
                for pf in root.find_poi_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 6)
                {
                    push_pf(pf);
                }
            }
        } else if !plan.focus_expansion_cells.is_empty() {
            let mut push_ef = |ef: EntFence| {
                if focus_fences.len() < 24
                    && !focus_fences
                        .iter()
                        .any(|x| x.block.offset == ef.block.offset)
                {
                    focus_fences.push(ef);
                }
            };
            if let Some((cla, clo)) = plan.focus_expansion_center {
                let p_cell = s2_cell_l30(cla, clo);
                for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
                    push_ef(ef);
                }
            }
            for &cell in plan.focus_expansion_cells.iter().take(24) {
                let cid = CellId(cell);
                let rmin = cid.range_min().0;
                let rmax = cid.range_max().0;
                for ef in root.find_ent_blocks_for_s2_range(rmin, rmax, 8) {
                    push_ef(ef);
                }
            }
        }
        for ef in &focus_fences {
            if !needed_ent_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset)
            {
                needed_ent_fences.push(*ef);
            }
        }

        let mut ent_map: HashMap<u32, TxgEntity> = HashMap::new();
        let mut focus_streets: Vec<TxgEntity> = Vec::new();
        let mut focus_pois: Vec<TxgEntity> = Vec::new();
        let mut seen_poi: HashSet<u32> = HashSet::new();
        for ef in &needed_ent_fences {
            let is_focus = focus_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset);
            if let Some(ents) =
                cache.get_shard_ent_block(sp, root.compression, *ef, missing)?
            {
                for e in ents.iter() {
                    if is_focus {
                        if plan.focus_expansion_is_address && e.layer == LAYER_STREET {
                            focus_streets.push(e.clone());
                        } else if matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE)
                            && seen_poi.insert(e.hilbert_id)
                        {
                            focus_pois.push(e.clone());
                        }
                    }
                    if plan.entity_ids.binary_search(&e.hilbert_id).is_ok() {
                        ent_map.insert(e.hilbert_id, e.clone());
                    }
                }
            }
        }
        for pf in &focus_poi_fences {
            if let Some(pois) =
                cache.get_shard_poi_block(sp, root.compression, *pf, missing)?
            {
                for e in pois.iter() {
                    if seen_poi.insert(e.hilbert_id) {
                        focus_pois.push(e.clone());
                    }
                }
            }
        }

        // Parallel `ENTS + ADDR + local ADMIN` prefetch: if `ENTS` has cache misses on an address
        // query, piggyback the top street's `ADDR` block(s) AND narrow-focus local `ADMIN` block(s)
        // in the EXACT SAME Range batch so Stage 6 resolves in 0 extra RTTs!
        if !missing.is_empty() && !root.addr_fences.is_empty() {
            let amrs = &shard_attr_hits[si];
            let mut prefetched_addr: HashSet<u64> = HashSet::new();
            let mut prefetched_admin: HashSet<u64> = HashSet::new();
            for (interp, per_amr_hids) in plan.interp_entities.iter().take(2) {
                let unmapped_hns = extract_unmapped_house_numbers(tokens, interp.mask | unit_mask);
                if !unmapped_hns.is_empty() {
                    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                        let amr = &amrs[amr_idx];
                        if hids.is_empty() || hids.len() > 8 {
                            continue;
                        }
                        if !attr_has_street_suffix(&amr.row.norm) && hids.len() > 3 {
                            continue;
                        }
                        let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                            *idx < amr.start
                                && is_house_number_adjacent(tokens, *idx, amr.start, amr.len)
                                && lh.len() <= 5
                                && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                        });
                        let mut keys: Vec<u64> = Vec::new();
                        for (tok_idx, hn) in &unmapped_hns {
                            if !is_house_number_adjacent(tokens, *tok_idx, amr.start, amr.len) {
                                continue;
                            }
                            if *tok_idx >= amr.start + amr.len
                                && *tok_idx < 64
                                && (global_query_zip_mask & (1u64 << *tok_idx)) != 0
                                && (has_leading_hn || hn.len() >= 5)
                            {
                                continue;
                            }
                            for cand in collect_street_hn_candidates(
                                tokens,
                                *tok_idx,
                                hn,
                                amr.start,
                                interp.mask | unit_mask,
                            ) {
                                let k = hn_sort_key(&cand);
                                if !keys.contains(&k) {
                                    keys.push(k);
                                }
                            }
                        }
                        if keys.is_empty() {
                            continue;
                        }
                        for &hid in hids.iter().take(4) {
                            for &k in keys.iter().take(2) {
                                for af in root.find_addr_blocks(hid, Some(k), 1) {
                                    if prefetched_addr.len() < 4
                                        && prefetched_addr.insert(af.block.offset)
                                    {
                                        let _ = cache.get_shard_addr_block(
                                            sp,
                                            root.compression,
                                            af.block,
                                            missing,
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
                if interp.focus_area_sr < 2.0e-5 {
                    if let Some((la, lo)) = interp.focus.approx_center() {
                        let fp = cover_point(la, lo, 2_000.0, 4);
                        for &c in fp.cells() {
                            let cid = CellId(c);
                            for af in root.find_admin_blocks_for_s2_range(
                                cid.range_min().0,
                                cid.range_max().0,
                                1,
                            ) {
                                if prefetched_admin.len() < 2
                                    && prefetched_admin.insert(af.block.offset)
                                {
                                    let _ = cache.get_shard_admin_block(
                                        sp,
                                        root.compression,
                                        af.block,
                                        missing,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
        }

        shard_entities.push(ent_map);
        shard_focus_streets.push(focus_streets);
        shard_focus_pois.push(focus_pois);
    }
    Ok(EntityStage {
        shard_entities,
        shard_focus_streets,
        shard_focus_pois,
    })
}

/// Stage 6: Plan and load all `(street_hid, hn_key)` `ADDR` blocks + local `ADMIN` blocks in 1 RTT.
#[allow(clippy::too_many_arguments)]
pub(super) fn stage_load_addrs_and_locals(
    roots: &[(String, std::sync::Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    shard_entities: &[HashMap<u32, TxgEntity>],
    shard_attr_hits: &[Vec<MatchedAmr>],
    shard_focus_streets: &[Vec<TxgEntity>],
    tokens: &[String],
    unit_mask: u64,
    global_query_zip_mask: u64,
    is_intersection_query: bool,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<AddrAndLocalStage> {
    let mut addr_lookups: BTreeSet<(usize, u32, u64)> = BTreeSet::new();
    let mut intersection_streets: BTreeSet<(usize, u32)> = BTreeSet::new();
    let mut rescued_streets_by_shard: Vec<Vec<RescuedStreet>> = vec![Vec::new(); roots.len()];

    for (si, plan) in shard_plans.iter().enumerate() {
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let mut shard_street_budget = 0usize;
        let mut seen_street_in_shard: HashSet<u32> = HashSet::new();

        for (interp, per_amr_hids) in &plan.interp_entities {
            let unmapped_hns = extract_unmapped_house_numbers(tokens, interp.mask | unit_mask);
            if unmapped_hns.is_empty() {
                // For cross-street intersection queries (`Market St & 4th St, San Francisco`),
                // load rooftop ADDR blocks for candidate street entities so multi-block streets
                // whose simplified polyline only retained one sub-linestring still intersect cleanly.
                if is_intersection_query {
                    let (anchor, _) = compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
                    let mut street_amr_cnt = 0usize;
                    let mut per_amr_streets: Vec<Vec<&TxgEntity>> = Vec::new();
                    for hids in per_amr_hids {
                        let mut segs: Vec<&TxgEntity> = hids
                            .iter()
                            .filter_map(|hid| ent_map.get(hid))
                            .filter(|e| e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0))
                            .collect();
                        if !segs.is_empty() {
                            if let Some((ala, alo)) = anchor {
                                segs.sort_by(|a, b| {
                                    haversine_meters(a.lat, a.lon, ala, alo)
                                        .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                                });
                            }
                            street_amr_cnt += 1;
                            per_amr_streets.push(segs);
                        }
                    }
                    if street_amr_cnt >= 2 {
                        for segs in per_amr_streets {
                            for st in segs.into_iter().take(3) {
                                intersection_streets.insert((si, st.hilbert_id));
                            }
                        }
                    }
                }
                continue;
            }
            let (anchor, _) = compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[amr_idx];
                let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                    *idx < amr.start
                        && is_house_number_adjacent(tokens, *idx, amr.start, amr.len)
                        && lh.len() <= 5
                        && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                });
                let mut adj_hn_keys: Vec<u64> = Vec::new();
                for (tok_idx, hn) in &unmapped_hns {
                    if !is_house_number_adjacent(tokens, *tok_idx, amr.start, amr.len) {
                        continue;
                    }
                    // Never hijack a trailing postal code (`93400`, `60220`) as a house number —
                    // unless the interpretation ALREADY matched a separate postal code (`97045` in
                    // `"Molalla Avenue 19574 Oregon 97045"`) and there is no leading house number!
                    let interp_already_has_zip = (interp.mask & global_query_zip_mask) != 0;
                    if *tok_idx >= amr.start + amr.len
                        && *tok_idx < 64
                        && (global_query_zip_mask & (1u64 << *tok_idx)) != 0
                        && (has_leading_hn || (!interp_already_has_zip && hn.len() >= 5))
                    {
                        continue;
                    }
                    for cand in collect_street_hn_candidates(
                        tokens,
                        *tok_idx,
                        hn,
                        amr.start,
                        interp.mask | unit_mask,
                    ) {
                        let k = hn_sort_key(&cand);
                        if !adj_hn_keys.contains(&k) {
                            adj_hn_keys.push(k);
                        }
                    }
                }
                if adj_hn_keys.is_empty() {
                    continue;
                }
                let mut street_segs: Vec<&TxgEntity> = hids
                    .iter()
                    .filter_map(|hid| ent_map.get(hid))
                    .filter(|e| e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0))
                    .collect();
                if let Some((ala, alo)) = anchor {
                    street_segs.sort_by(|a, b| {
                        haversine_meters(a.lat, a.lon, ala, alo)
                            .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                            .then_with(|| a.hilbert_id.cmp(&b.hilbert_id))
                    });
                }
                for (seg_idx, st) in street_segs.into_iter().take(24).enumerate() {
                    if shard_street_budget >= 42 {
                        break;
                    }
                    if !seen_street_in_shard.insert(st.hilbert_id) {
                        continue;
                    }
                    shard_street_budget += 1;
                    let key_cap = if seg_idx < 4 { 3 } else { 1 };
                    for &k in adj_hn_keys.iter().take(key_cap) {
                        addr_lookups.insert((si, st.hilbert_id, k));
                    }
                }
            }
        }

        if !shard_focus_streets[si].is_empty() {
            let rescued = find_rescued_streets(
                tokens,
                unit_mask,
                global_query_zip_mask,
                plan,
                amrs,
                ent_map,
                &shard_focus_streets[si],
            );
            for (segs, hn_str, _, _) in &rescued {
                let k = hn_sort_key(hn_str);
                for st in segs.iter().take(4) {
                    if st.flags & ENT_FLAG_HAS_ADDRS != 0 {
                        addr_lookups.insert((si, st.hilbert_id, k));
                    }
                }
            }
            rescued_streets_by_shard[si] = rescued;
        }
    }

    // Fetch `ADDR` blocks + local `ADMIN` blocks in parallel!
    let mut addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>> = HashMap::new();
    let mut seen_addr_blocks: HashSet<(usize, u64)> = HashSet::new();
    let dense_addr_fanout = addr_lookups.len() > 14;
    for (lookup_idx, &(si, street_hid, hn_key)) in addr_lookups.iter().enumerate() {
        let (sp, root) = &roots[si];
        let max_addr_blks = if dense_addr_fanout && lookup_idx >= 10 { 1 } else { 2 };
        let fences = root.find_addr_blocks(street_hid, Some(hn_key), max_addr_blks);
        for af in fences {
            if !seen_addr_blocks.insert((si, af.block.offset)) {
                continue;
            }
            if let Some(rows) =
                cache.get_shard_addr_block(sp, root.compression, af.block, missing)?
            {
                for a in rows.iter() {
                    addr_by_street
                        .entry((si, a.street_hilbert_id))
                        .or_default()
                        .push(a.clone());
                }
            }
        }
    }
    for &(si, street_hid) in &intersection_streets {
        let (sp, root) = &roots[si];
        let fences = root.find_addr_blocks(street_hid, None, 10);
        for af in fences {
            if !seen_addr_blocks.insert((si, af.block.offset)) {
                continue;
            }
            if let Some(rows) =
                cache.get_shard_addr_block(sp, root.compression, af.block, missing)?
            {
                for a in rows.iter() {
                    addr_by_street
                        .entry((si, a.street_hilbert_id))
                        .or_default()
                        .push(a.clone());
                }
            }
        }
    }

    // Collect local ADMIN blocks deterministically around the top interpretation entities!
    let mut admin_locals_by_shard: Vec<Vec<TxgAdmin>> = vec![Vec::new(); roots.len()];
    for (si, (sp, root)) in roots.iter().enumerate() {
        let mut probe_points: Vec<(f64, f64)> = Vec::new();
        for (_, per_amr_hids) in &shard_plans[si].interp_entities {
            for hids in per_amr_hids {
                for &hid in hids.iter().take(4) {
                    if let Some(e) = shard_entities[si].get(&hid) {
                        if !probe_points
                            .iter()
                            .any(|&(la, lo)| haversine_meters(la, lo, e.lat, e.lon) < 3_000.0)
                        {
                            probe_points.push((e.lat, e.lon));
                        }
                        if probe_points.len() >= 3 {
                            break;
                        }
                    }
                }
                if probe_points.len() >= 3 {
                    break;
                }
            }
            if probe_points.len() >= 3 {
                break;
            }
        }
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        for (la, lo) in probe_points {
            let fp = cover_point(la, lo, 2_000.0, 4);
            for &c in fp.cells() {
                let cid = CellId(c);
                for af in
                    root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1)
                {
                    if admin_fences.len() < 3
                        && !admin_fences
                            .iter()
                            .any(|x| x.block.offset == af.block.offset)
                    {
                        admin_fences.push(af);
                    }
                }
            }
        }
        for af in admin_fences {
            if let Some(rows) =
                cache.get_shard_admin_block(sp, root.compression, af.block, missing)?
            {
                admin_locals_by_shard[si].extend(rows.iter().cloned());
            }
        }
    }
    Ok(AddrAndLocalStage {
        addr_by_street,
        admin_locals_by_shard,
        rescued_streets_by_shard,
    })
}

pub(super) type RescuedStreet = (Vec<TxgEntity>, String, f64, Option<(f64, f64)>);

pub(super) fn expand_unit_mask(tokens: &[String], mut unit_mask: u64) -> u64 {
    for i in 0..tokens.len().min(63) {
        if (unit_mask & (1u64 << i)) == 0
            && is_unit_designator(&tokens[i])
            && tokens.get(i + 1).is_some_and(|n| {
                // Never treat `"FL <5-digit ZIP>"` (e.g. `"Key West FL 33040"`) as `"Floor <ZIP>"`!
                // No building has a 4+ digit numeric floor number.
                if tokens[i] == "fl"
                    && n.len() >= 4
                    && n.bytes().all(|b| b.is_ascii_digit())
                {
                    return false;
                }
                !n.is_empty()
                    && n.len() <= 6
                    && n.bytes().any(|b| b.is_ascii_digit())
                    && n.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            let has_other_num = tokens.iter().enumerate().any(|(j, t)| {
                j != i + 1
                    && (j >= 64 || (unit_mask & (1u64 << j)) == 0)
                    && !t.is_empty()
                    && t.bytes().any(|b| b.is_ascii_digit())
            });
            if has_other_num {
                unit_mask |= 1u64 << i;
                if i + 1 < 64 {
                    unit_mask |= 1u64 << (i + 1);
                }
            }
        }
    }
    unit_mask
}

pub(super) fn compute_global_zip_mask(
    tokens: &[String],
    unit_mask: u64,
    shard_attr_hits: &[Vec<MatchedAmr>],
) -> u64 {
    let mut mask = 0u64;
    for amrs in shard_attr_hits {
        for amr in amrs {
            if amr.exact {
                let is_num_zip = amr.len == 1
                    && (4..=5).contains(&amr.row.norm.len())
                    && amr.row.norm.bytes().all(|b| b.is_ascii_digit());
                let is_fine_zip =
                    (1..=2).contains(&amr.len) && is_fine_unit_postcode(&amr.row.norm);
                if is_num_zip || is_fine_zip {
                    mask |= amr.mask;
                }
            }
        }
    }
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) == 0 && is_likely_zip_token(tokens, idx, tok) {
            mask |= 1u64 << idx;
        }
        if idx + 1 < tokens.len()
            && idx < 63
            && (unit_mask & (1u64 << idx)) == 0
            && (unit_mask & (1u64 << (idx + 1))) == 0
            && idx > 0
            && tok.bytes().all(|b| b.is_ascii_digit())
            && tokens[idx + 1].bytes().all(|b| b.is_ascii_digit())
            && matches!(
                (tok.len(), tokens[idx + 1].len()),
                (2, 3) | (3, 2) | (3, 4) | (4, 3) | (5, 3)
            )
        {
            mask |= (1u64 << idx) | (1u64 << (idx + 1));
        }
    }
    mask
}

fn find_rescued_streets(
    tokens: &[String],
    unit_mask: u64,
    global_query_zip_mask: u64,
    plan: &ShardInterpPlan,
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
    rescue_candidates: &[TxgEntity],
) -> Vec<RescuedStreet> {
    // Select the best admin/postal container interpretation using VERIFIED AMR masks (counting
    // ONLY AMRs that materialized >= 1 entity inside focus, never phantom coarsened S2 street
    // overlaps like `Via Petrarca` inside `Sora` or `Via Mattei` inside `Due Carrare`!).
    let select_container = |require_zip: bool| -> Option<(&Interp, u64, (f64, f64))> {
        let mut best: Option<(&Interp, u64, (f64, f64))> = None;
        for (interp, per_amr) in &plan.interp_entities {
            let has_narrow = interp.amr_indices.len() >= 2
                && interp.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });
            let mut verified_mask = 0u64;
            for (&ai, hids) in interp.amr_indices.iter().zip(per_amr.iter()) {
                let row = &amrs[ai].row;
                let skipped_broad = has_narrow
                    && !matches!(row.postings, AttrPostings::Inline(_))
                    && !attr_has_street_suffix(&row.norm)
                    && row.entity_count > 4_000
                    && row.footprint.area_steradians() > 1.0e-3;
                if !amrs[ai].exact && attr_has_street_suffix(&row.norm) {
                    continue;
                }
                if !hids.is_empty() || skipped_broad {
                    verified_mask |= amrs[ai].mask;
                }
            }
            if verified_mask == 0 {
                continue;
            }
            if require_zip
                && global_query_zip_mask != 0
                && (verified_mask & global_query_zip_mask) == 0
            {
                continue;
            }
            if !require_zip && interp.focus_area_sr >= 2.5e-3 {
                continue;
            }
            let has_admin_container = per_amr.iter().any(|hids| {
                hids.iter().any(|hid| {
                    ent_map.get(hid).is_some_and(|e| {
                        matches!(
                            e.layer,
                            LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD | LAYER_POSTALCODE
                        )
                    })
                })
            });
            if !has_admin_container {
                continue;
            }
            // Prefer the tightest matched non-postcode locality/admin center when available so
            // multi-town rural postcodes don't penalize streets inside the named municipality!
            let loc_anchor = interp
                .amr_indices
                .iter()
                .zip(per_amr.iter())
                .filter(|&(&ai, _)| {
                    let row = &amrs[ai].row;
                    !row.norm.bytes().all(|b| b.is_ascii_digit())
                        && !attr_has_street_suffix(&row.norm)
                        && row.footprint.area_steradians() < 1.5e-3
                })
                .flat_map(|(&ai, hids)| {
                    let area = amrs[ai].row.footprint.area_steradians();
                    hids.iter().filter_map(move |hid| {
                        ent_map
                            .get(hid)
                            .filter(|e| {
                                matches!(
                                    e.layer,
                                    LAYER_LOCALITY | LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD
                                )
                            })
                            .map(|e| (area, (e.lat, e.lon)))
                    })
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, pt)| pt);
            let (anchor_opt, _) = compute_interp_anchor(interp, per_amr, amrs, ent_map);
            let Some(anchor) = loc_anchor.or(anchor_opt) else {
                continue;
            };
            let better = match best {
                None => true,
                Some((prev, prev_vm, _)) => {
                    verified_mask.count_ones() > prev_vm.count_ones()
                        || (verified_mask.count_ones() == prev_vm.count_ones()
                            && interp.focus_area_sr < prev.focus_area_sr)
                }
            };
            if better {
                best = Some((interp, verified_mask, anchor));
            }
        }
        best
    };
    let Some((_top_interp, top_mask, top_anchor_pt)) =
        select_container(true).or_else(|| select_container(false))
    else {
        return Vec::new();
    };
    let top_anchor = Some(top_anchor_pt);
    let unmapped_hns = extract_unmapped_house_numbers(tokens, top_mask | unit_mask);
    let Some((hn_i, hn_str)) = unmapped_hns
        .iter()
        .find(|(idx, _)| *idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
    else {
        return Vec::new();
    };

    let blocked = top_mask | unit_mask | global_query_zip_mask;
    let mut after = Vec::new();
    let mut after_mask = 0u64;
    for j in (*hn_i + 1)..tokens.len().min(*hn_i + 8) {
        if (j < 64 && (blocked & (1u64 << j)) != 0)
            || is_zip_plus4_extension(tokens, j)
            || is_house_number_prefix(tokens, j)
        {
            break;
        }
        after.push(tokens[j].clone());
        if j < 64 {
            after_mask |= 1u64 << j;
        }
    }
    let mut before = Vec::new();
    let mut before_mask = 0u64;
    if *hn_i > 0 {
        let mut j = *hn_i - 1;
        loop {
            if (j < 64 && (blocked & (1u64 << j)) != 0) || is_zip_plus4_extension(tokens, j) {
                break;
            }
            if !is_house_number_prefix(tokens, j) {
                before.push(tokens[j].clone());
            }
            if j < 64 {
                before_mask |= 1u64 << j;
            }
            if j == 0 || before.len() >= 6 {
                break;
            }
            j -= 1;
        }
        before.reverse();
    }
    let has_word = |v: &[String]| {
        v.iter()
            .any(|t| t.len() >= 3 && t.chars().any(|c| c.is_alphabetic()))
    };
    let has_affix = |v: &[String]| {
        v.first()
            .is_some_and(|t| texspace_text::is_bare_street_affix(t))
            || v.last()
                .is_some_and(|t| texspace_text::is_bare_street_affix(t))
    };
    // Handle BOTH `number + street` (`123 Main St`) and European/LatAm `street + number`
    // (`Via Mattei 11/D Due Carrare`, `Via Cimarosa 14 Sorso Sardegna`) without discarding `before`
    // whenever an unmapped region/suburb word appears after the house number!
    let mut side_cands: Vec<(Vec<String>, u64)> = Vec::new();
    match (has_word(&after), has_word(&before)) {
        (true, true) => {
            if has_affix(&before) && !has_affix(&after) {
                side_cands.push((before, before_mask));
            } else if has_affix(&after) && !has_affix(&before) {
                side_cands.push((after, after_mask));
            } else {
                side_cands.push((after, after_mask));
                side_cands.push((before, before_mask));
            }
        }
        (true, false) => side_cands.push((after, after_mask)),
        (false, true) => side_cands.push((before, before_mask)),
        (false, false) => return Vec::new(),
    }

    let hn_mask = if *hn_i < 64 { 1u64 << *hn_i } else { 0 };
    let mut by_name: HashMap<String, (f64, Vec<TxgEntity>)> = HashMap::new();
    for (street_toks, street_mask) in side_cands {
        let explained_mask = top_mask | unit_mask | hn_mask | street_mask;
        let covered_strs: Vec<&str> = tokens
            .iter()
            .enumerate()
            .filter(|&(i, _)| i < 64 && (explained_mask & (1u64 << i)) != 0)
            .map(|(_, t)| t.as_str())
            .collect();
        let unexplained_nonstop = tokens
            .iter()
            .enumerate()
            .filter(|&(i, t)| {
                i < 64
                    && (explained_mask & (1u64 << i)) == 0
                    && !covered_strs.contains(&t.as_str())
                    && !is_zip_plus4_extension(tokens, i)
                    && !is_house_number_prefix(tokens, i)
                    && !texspace_text::is_stopword(t)
            })
            .count();
        let max_unexplained = if has_affix(&street_toks) { 3 } else { 1 };
        if unexplained_nonstop > max_unexplained {
            continue;
        }

        let q_dir = street_toks
            .first()
            .and_then(|t| canonical_dir_str(t))
            .or_else(|| street_toks.last().and_then(|t| canonical_dir_str(t)));
        // Strip leading/trailing bare street affixes before whole-core phonetic matching so
        // prefix-type streets (`"ulitsa ..."`, `"avenida ..."`, `"prospekt ..."`) never collide
        // on the shared 4-char Double Metaphone of the street type!
        let core_of = |s: &str| -> String {
            s.split_whitespace()
                .filter(|t| !texspace_text::is_bare_street_affix(t))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let target_core = core_of(&normalize_attribute(&street_toks.join(" ")));
        let target_phon = double_metaphone(&target_core);

        for st in rescue_candidates {
            let sn = normalize_attribute(&st.name);
            let mut eff = score_local_street_rescue(&street_toks, &sn, q_dir);
            if eff < 0.83
                && street_toks.len() >= 2
                && target_core.len() >= 5
                && !target_phon.0.is_empty()
            {
                let sn_core = core_of(&sn);
                if sn_core.len() >= 5
                    && double_metaphone(&sn_core).0 == target_phon.0
                    && jaro_winkler(&target_core, &sn_core) >= 0.86
                {
                    eff = eff.max(0.85);
                }
            }
            if eff >= 0.83 {
                let dist_pen = top_anchor
                    .map(|(ala, alo)| {
                        let d_km = haversine_meters(ala, alo, st.lat, st.lon) / 1000.0;
                        if d_km > 8.0 { -0.15 } else { 0.03 / (1.0 + d_km / 2.0) }
                    })
                    .unwrap_or(0.0);
                let s = eff + dist_pen;
                let entry = by_name.entry(sn).or_insert_with(|| (s, Vec::new()));
                if s > entry.0 {
                    entry.0 = s;
                }
                if !entry.1.iter().any(|x| x.hilbert_id == st.hilbert_id) {
                    entry.1.push(st.clone());
                }
            }
        }
    }
    let mut scored: Vec<RescuedStreet> = by_name
        .into_values()
        .map(|(best_s, mut segs)| {
            if let Some((ala, alo)) = top_anchor {
                segs.sort_by(|a, b| {
                    haversine_meters(a.lat, a.lon, ala, alo)
                        .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                        .then_with(|| a.hilbert_id.cmp(&b.hilbert_id))
                });
            }
            segs.truncate(8);
            (segs, hn_str.clone(), best_s, top_anchor)
        })
        .collect();
    scored.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.0[0].hilbert_id.cmp(&b.0[0].hilbert_id))
    });
    // When an exact-token local street exists inside the 5.5 km focus (`sim >= 0.985`, e.g.
    // `Via Mattei` -> `Via Enrico Mattei`, `Via Petrarca` -> `Via Francesco Petrarca`), drop
    // fuzzy-typo distractions (`sim < 0.98`) so they cannot steal #1 via a lucky rooftop!
    if scored.first().is_some_and(|top| top.2 >= 0.985) {
        scored.retain(|x| x.2 >= 0.98);
    }
    scored.truncate(6);
    scored
}

