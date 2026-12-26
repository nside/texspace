//! Sans-I/O range-fetch pipeline stages (Stages 3–6) for TXG forward search.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{Footprint, cover_point, haversine_meters};
use texspace_text::query_parse::*;
use texspace_text::{
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_unambiguous_street_prefix,
    name_mentions_airport, normalize_attribute,
};

use super::admin::entity_closest_point_and_dist_m;
use super::cache::TxgCache;
use super::fuzzy::{
    damerau_levenshtein_bounded, early_transposition_variants, find_neighbor_str_fences,
    fuzzy_lookup_in_attr_blocks, is_fuzzy_eligible,
};
use super::helpers::{
    SOURCE_CANONICAL, collect_s2_fences_for_cells, first_clause_break, interp_has_narrow_amr,
    is_iata_query, is_skipped_broad_admin, push_unique_fence, query_mentions_airport,
    should_skip_long_span, span_crosses_clause_break, verified_interp_mask,
};
use super::house::*;
use super::router::SpanCandidate;
use super::search_rescue::{RescueQuery, RescuedStreet, find_rescued_streets};
use super::types::*;
use crate::codec::{BlockRef, hn_sort_key, s2_cell_l30};
use crate::format::*;
use crate::v4::{PoiFence, PoiTokRow};

pub(super) struct AttrMacroStage {
    pub shard_attr_hits: Vec<Vec<MatchedAmr>>,
    pub shard_macros: Vec<Arc<Vec<TxgAdmin>>>,
}

#[derive(Clone, Copy)]
pub(super) struct SearchQueryCtx<'a> {
    pub query: &'a str,
    pub trimmed: &'a str,
    pub tokens: &'a [String],
    pub unit_display: Option<&'a str>,
    pub unit_mask: u64,
    pub clause_break_mask: u64,
    pub query_postcodes: &'a [String],
    pub global_query_zip_mask: u64,
    pub is_intersection_query: bool,
    pub focus_pt: Option<(f64, f64)>,
    pub limit: usize,
}

#[derive(Clone, Copy)]
struct ShardStageCtx<'a> {
    sp: &'a str,
    root: &'a ShardRoot,
    plan: &'a ShardInterpPlan,
    amrs: &'a [MatchedAmr],
}

struct MaterializeCtx<'a> {
    interp: &'a Interp,
    amrs: &'a [MatchedAmr],
    has_narrow_amr: bool,
    is_intersection_query: bool,
    is_major_macro_single: bool,
    focus_ranges: &'a [(u64, u64)],
    local_range_tiers: &'a [Vec<(u64, u64)>],
    narrow_center_pt: Option<(f64, f64)>,
    narrow_amr_tiers: &'a [Vec<(u64, u64)>],
}

#[derive(Clone, Copy)]
struct TokProbeState {
    eff_focus_center: Option<(f64, f64)>,
    exact_anchor_center: Option<(f64, f64)>,
    any_plan_ent_missing: bool,
}

#[derive(Clone, Copy)]
struct TokSelectCfg {
    eff_focus_center: Option<(f64, f64)>,
    fuzzy_is_street: bool,
    max_hids: usize,
    max_blocks: usize,
}

struct AddrLoadState {
    seen_blocks: HashSet<(usize, u64)>,
    addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>>,
}

#[inline]
fn push_unique_cells(out: &mut Vec<u64>, cells: &[u64]) {
    for &c in cells {
        if !out.contains(&c) {
            out.push(c);
        }
    }
}

pub(super) struct EntityStage {
    pub shard_entities: Vec<HashMap<u32, TxgEntity>>,
    pub shard_focus_streets: Vec<Vec<TxgEntity>>,
    pub shard_focus_pois: Vec<Vec<TxgEntity>>,
    pub shard_poi_tok_df: Vec<HashMap<String, usize>>,
}

pub(super) struct AddrAndLocalStage {
    pub addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>>,
    pub admin_locals_by_shard: Vec<Vec<TxgAdmin>>,
    pub rescued_streets_by_shard: Vec<Vec<RescuedStreet>>,
}

/// Stage 3: Load all candidate `ATTR` leaf blocks + TXS4 boot-resident `ADMIN_NAMES` (0 extra RTTs!).
pub(super) fn stage_load_attrs_and_macros(
    roots: &[(String, Arc<ShardRoot>)],
    tokens: &[String],
    clause_break_mask: u64,
    spans: &[SpanCandidate],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<AttrMacroStage> {
    let mut shard_attr_hits: Vec<Vec<MatchedAmr>> = Vec::with_capacity(roots.len());
    let mut shard_macros: Vec<Arc<Vec<TxgAdmin>>> = Vec::with_capacity(roots.len());

    for (sp, root) in roots {
        let mut needed_fences: Vec<BlockRef> = Vec::new();
        for sc in spans {
            if should_skip_long_span(tokens, sc.start, sc.len) {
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
        let missing_before_shard = missing.len();
        let mut block_map: HashMap<u64, Arc<Vec<AttrRow>>> = HashMap::new();
        for bref in needed_fences {
            if let Some(rows) = cache.get_shard_attr_block(sp, root.compression, bref, missing)? {
                block_map.insert(bref.offset, rows);
            }
        }
        let macros = cache
            .get_shard_admin_names(sp, root.compression, root.admin_names_block, missing)?
            .unwrap_or_default();
        shard_macros.push(Arc::clone(&macros));

        let shard_base_ready = missing.len() == missing_before_shard;
        let mut matched_amrs: Vec<MatchedAmr> = Vec::new();
        if shard_base_ready {
            let macro_idx = cache.get_or_build_macro_index(&macros);
            let is_known_macro_admin = |norm: &str| -> bool {
                macro_idx.exact.get(norm).is_some_and(|idxs| {
                    idxs.iter().any(|&mi| {
                        macros
                            .get(mi)
                            .is_some_and(|m| m.layer <= LAYER_LOCALITY && m.pop_q8 >= 100)
                    })
                })
            };
            let lookup_row = |key: &str, bmap: &HashMap<u64, Arc<Vec<AttrRow>>>| -> Option<AttrRow> {
                let f = find_str_fence(&root.attr_fences, key)?;
                let rows = bmap.get(&f.block.offset)?;
                let idx = rows.binary_search_by(|r| r.norm.as_str().cmp(key)).ok()?;
                Some(rows[idx].clone())
            };
            let lookup_fuzzy = |key: &str, bmap: &HashMap<u64, Arc<Vec<AttrRow>>>| {
                fuzzy_lookup_in_attr_blocks(
                    &root.attr_fences,
                    bmap,
                    key,
                    |r| r.norm.as_str(),
                    |r| r.entity_count as u64,
                )
                .map(|(row, _, score, _)| (row, score))
            };

            let mut exact_covered_mask = 0u64;
            let mut exact_multi_spans: Vec<(usize, u64)> = Vec::new();
            let mut exact_any_multi_masks: Vec<u64> = Vec::new();
            for sc in spans {
                if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                    || should_skip_long_span(tokens, sc.start, sc.len)
                {
                    continue;
                }
                if let Some(row) = sc
                    .lookups
                    .iter()
                    .find_map(|(lk, _, _, _)| lookup_row(lk, &block_map))
                {
                    exact_covered_mask |= sc.mask;
                    if sc.len >= 2 {
                        exact_any_multi_masks.push(sc.mask);
                        if row.entity_count > 4 {
                            exact_multi_spans.push((sc.len, sc.mask));
                        }
                    }
                }
            }

            // Fallback probe for cross-fence typos and early-char transpositions.
            let mut trans_fences: Vec<BlockRef> = Vec::new();
            for sc in spans {
                let fuzzy_len_ok =
                    sc.len <= 2 || (sc.len <= 4 && attr_has_street_suffix(&sc.raw_norm));
                if !fuzzy_len_ok
                    || span_crosses_clause_break(sc.start, sc.len, clause_break_mask)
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
                let starts_with_st_prefix = sc
                    .raw_norm
                    .split_whitespace()
                    .next()
                    .is_some_and(is_unambiguous_street_prefix);
                let covered_straddle = !has_uncovered_tok
                    && exact_any_multi_masks
                        .iter()
                        .any(|&mm| (mm & sc.mask) != 0 && (mm & !sc.mask) != 0);
                let ends_with_st_suffix = sc.len >= 2
                    && !starts_with_st_prefix
                    && !covered_straddle
                    && sc
                        .raw_norm
                        .split_whitespace()
                        .last()
                        .is_some_and(|w| is_bare_street_affix(w) && !texspace_text::is_directional(w));
                let suffix_fixed = fuzzy_canonicalize_suffix_subseq(&sc.raw_norm);
                let inside_exact_phrase = exact_multi_spans
                    .iter()
                    .any(|&(mlen, mmask)| mlen > sc.len && (sc.mask & mmask) == sc.mask);
                let obscure_span = !inside_exact_phrase
                    && exact_row.as_ref().is_some_and(|r| {
                        r.entity_count <= 4 && !is_known_macro_admin(&r.norm)
                    })
                    && (sc.len == tokens.len() || sc.raw_norm.chars().count() >= 5);
                if (exact_row.is_none()
                    && (has_uncovered_tok || ends_with_st_suffix || suffix_fixed.is_some()))
                    || obscure_span
                {
                    let fuzzy_key = suffix_fixed.as_deref().unwrap_or(&sc.raw_norm);
                    for nf in find_neighbor_str_fences(&root.attr_fences, fuzzy_key) {
                        if !block_map.contains_key(&nf.block.offset)
                            && !trans_fences.contains(&nf.block)
                        {
                            trans_fences.push(nf.block);
                        }
                    }
                    if sc.len <= 2
                        && (exact_row.is_none() || obscure_span)
                        && lookup_fuzzy(fuzzy_key, &block_map).is_none()
                    {
                        for tv in early_transposition_variants(fuzzy_key) {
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
            let missing_before_trans = missing.len();
            for bref in trans_fences {
                if let Some(rows) =
                    cache.get_shard_attr_block(sp, root.compression, bref, missing)?
                {
                    block_map.insert(bref.offset, rows);
                }
            }

            if missing.len() == missing_before_trans {
                for sc in spans {
                    if should_skip_attr_span(tokens, sc.start, sc.len, &sc.raw_norm)
                        || should_skip_long_span(tokens, sc.start, sc.len)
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

                    let obscure_exact = matched_amrs.last().is_some_and(|m| {
                        m.mask == sc.mask
                            && m.row.entity_count <= 4
                            && !is_known_macro_admin(&m.row.norm)
                    });
                    let obscure_standalone = sc.len == tokens.len() && obscure_exact;
                    let obscure_multi = sc.len < tokens.len()
                        && obscure_exact
                        && sc.raw_norm.chars().count() >= 5;
                    let has_uncovered_tok = (sc.mask & !exact_covered_mask) != 0;
                    let starts_with_st_prefix = sc
                        .raw_norm
                        .split_whitespace()
                        .next()
                        .is_some_and(is_unambiguous_street_prefix);
                    let straddles_exact_multi = exact_any_multi_masks
                        .iter()
                        .any(|&mm| (mm & sc.mask) != 0 && (mm & !sc.mask) != 0);
                    let ends_with_st_suffix = sc.len >= 2
                        && !starts_with_st_prefix
                        && !straddles_exact_multi
                        && sc
                            .raw_norm
                            .split_whitespace()
                            .last()
                            .is_some_and(|w| is_bare_street_affix(w) && !texspace_text::is_directional(w));
                    let suffix_fixed = fuzzy_canonicalize_suffix_subseq(&sc.raw_norm);
                    if (((!matched_primary && !matched_fallback)
                        && (has_uncovered_tok || ends_with_st_suffix || suffix_fixed.is_some()))
                        || obscure_standalone
                        || obscure_multi)
                        && (sc.len <= 2 || (sc.len <= 4 && attr_has_street_suffix(&sc.raw_norm)))
                        && !span_crosses_clause_break(sc.start, sc.len, clause_break_mask)
                        && is_fuzzy_eligible(&sc.raw_norm)
                    {
                        let fuzzy_key = suffix_fixed.as_deref().unwrap_or(&sc.raw_norm);
                        let fuzzy_hit = lookup_fuzzy(fuzzy_key, &block_map)
                            .or_else(|| {
                                if suffix_fixed.is_some() {
                                    lookup_fuzzy(&sc.raw_norm, &block_map)
                                } else {
                                    None
                                }
                            })
                            .or_else(|| {
                                if ((!matched_primary && !matched_fallback)
                                    || obscure_standalone
                                    || obscure_multi)
                                    && sc.len <= 2
                                {
                                    early_transposition_variants(fuzzy_key)
                                        .into_iter()
                                        .find_map(|tv| {
                                            lookup_row(&tv, &block_map)
                                                .map(|r| (r, 0.89))
                                                .or_else(|| lookup_fuzzy(&tv, &block_map))
                                        })
                                } else {
                                    None
                                }
                            });
                        if let Some((row, score)) = fuzzy_hit {
                            let allow = if obscure_standalone {
                                row.entity_count >= 10
                            } else if obscure_multi {
                                row.entity_count >= 6
                            } else {
                                true
                            };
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
    Ok(AttrMacroStage {
        shard_attr_hits,
        shard_macros,
    })
}

/// Materialize entity Hilbert IDs for one AMR inside `interp.focus`, probing concentric local
/// tiers first so high-Hilbert-ID viewport/district matches are never truncated!
fn materialize_amr_postings(
    sp: &str,
    root: &ShardRoot,
    mctx: &MaterializeCtx<'_>,
    ai: usize,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<(Vec<u32>, bool)> {
    let MaterializeCtx {
        interp,
        amrs,
        has_narrow_amr,
        is_intersection_query,
        is_major_macro_single,
        focus_ranges,
        local_range_tiers,
        narrow_center_pt,
        narrow_amr_tiers,
    } = *mctx;
    let row = &amrs[ai].row;
    let mut amr_loaded = true;
    let mut hids_ord: Vec<u32> = Vec::new();
    let mut hids_seen: HashSet<u32> = HashSet::new();
    let is_street_attr = attr_has_street_suffix(&row.norm);

    let push_inline = |pairs: &[(u64, u32)],
                       ranges: &[(u64, u64)],
                       cap: usize,
                       ord: &mut Vec<u32>,
                       seen: &mut HashSet<u32>| {
        for &(c, hid) in pairs {
            if ord.len() >= cap {
                break;
            }
            if cell_overlaps_ranges(c, ranges) && seen.insert(hid) {
                ord.push(hid);
            }
        }
    };

    match &row.postings {
        AttrPostings::Inline(pairs) => {
            for lr in local_range_tiers {
                if hids_ord.len() >= 48 {
                    break;
                }
                for &(c, hid) in pairs {
                    if cell_overlaps_ranges(c, lr) && hids_seen.insert(hid) {
                        hids_ord.push(hid);
                    }
                }
            }
            if (pairs.len() > 24 || (is_street_attr && pairs.len() > 16)) && hids_ord.len() < 32 {
                for nr in narrow_amr_tiers {
                    push_inline(pairs, nr, 48, &mut hids_ord, &mut hids_seen);
                }
            }
            if is_street_attr || hids_ord.len() < 48 {
                push_inline(pairs, focus_ranges, 48, &mut hids_ord, &mut hids_seen);
            }
            if is_street_attr && is_intersection_query && hids_ord.len() < 16 {
                if let Some((cla, clo)) = interp.focus.approx_center() {
                    let dilated = footprint_to_ranges(&cover_point(cla, clo, 8_000.0, 8));
                    push_inline(pairs, &dilated, 32, &mut hids_ord, &mut hids_seen);
                    if hids_ord.is_empty() {
                        let wide = footprint_to_ranges(&cover_point(cla, clo, 25_000.0, 12));
                        push_inline(pairs, &wide, 32, &mut hids_ord, &mut hids_seen);
                    }
                }
            } else if is_street_attr
                && hids_ord.len() < 16
                && pairs.len() > hids_ord.len()
                && (!hids_ord.is_empty() || interp.focus_area_sr < 3.0e-5)
            {
                if let Some((cla, clo)) =
                    narrow_center_pt.or_else(|| interp.focus.approx_center())
                {
                    let dilated = footprint_to_ranges(&cover_point(cla, clo, 6_000.0, 8));
                    push_inline(pairs, &dilated, 24, &mut hids_ord, &mut hids_seen);
                }
            }
        }
        AttrPostings::SpilledPages(pages) => {
            if !is_skipped_broad_admin(row, has_narrow_amr) {
                let is_narrow_focus = interp.focus_area_sr < 5.0e-3;
                let max_chunks = if (is_street_attr && is_narrow_focus) || row.entity_count <= 500 {
                    8
                } else if row.entity_count <= 4_000 {
                    6
                } else {
                    4
                };
                let mut scan_pages = |ranges: &[(u64, u64)],
                                      chunk_cap: usize,
                                      hid_limit: usize,
                                      ord_out: &mut Vec<u32>,
                                      seen_out: &mut HashSet<u32>,
                                      loaded_flag: &mut bool|
                 -> Result<()> {
                    let mut fetched_chunks = 0usize;
                    for p in pages {
                        if !block_overlaps_ranges(p.first_s2_cell, p.last_s2_cell, ranges) {
                            continue;
                        }
                        fetched_chunks += 1;
                        if fetched_chunks > chunk_cap {
                            break;
                        }
                        if let Some(lists) =
                            cache.get_shard_post_page(sp, root.compression, p.page, missing)?
                        {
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

                for lr in local_range_tiers {
                    if hids_ord.len() >= 32 {
                        break;
                    }
                    scan_pages(lr, max_chunks.max(6), 64, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                }
                if (row.entity_count > 48 || (is_street_attr && row.entity_count > 32))
                    && hids_ord.len() < 32
                {
                    let n_cap = if is_street_attr {
                        48
                    } else if is_major_macro_single {
                        16
                    } else {
                        32
                    };
                    let n_chunks = if is_street_attr {
                        max_chunks.max(8)
                    } else if is_major_macro_single {
                        3
                    } else {
                        max_chunks.max(6)
                    };
                    for nr in narrow_amr_tiers {
                        if hids_ord.len() >= n_cap {
                            break;
                        }
                        scan_pages(nr, n_chunks, n_cap, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                    }
                }
                if is_street_attr && is_intersection_query && amr_loaded {
                    let mut ix_ranges: Vec<(u64, u64)> = Vec::new();
                    for &other_ai in &interp.amr_indices {
                        if other_ai == ai {
                            continue;
                        }
                        let other = &amrs[other_ai].row;
                        if attr_has_street_suffix(&other.norm)
                            || other.footprint.area_steradians() < 1.0e-4
                        {
                            let ov = row.footprint.intersect(&other.footprint);
                            if !ov.is_empty() && ov.area_steradians() < interp.focus_area_sr * 0.9 {
                                ix_ranges.extend(footprint_to_ranges(&ov));
                            }
                        }
                    }
                    if !ix_ranges.is_empty() {
                        ix_ranges.sort_unstable();
                        scan_pages(&ix_ranges, max_chunks.max(6), 32, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                    }
                }
                let need_full_focus_scan = if is_major_macro_single {
                    hids_ord.is_empty()
                } else {
                    is_street_attr || hids_ord.len() < 24
                };
                if need_full_focus_scan && amr_loaded {
                    let lim = if is_street_attr && is_narrow_focus {
                        64
                    } else if is_major_macro_single {
                        16
                    } else {
                        48
                    };
                    scan_pages(focus_ranges, max_chunks, lim, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                }
                if is_street_attr
                    && amr_loaded
                    && hids_ord.len() < 16
                    && (is_intersection_query || interp.focus_area_sr < 3.0e-5)
                {
                    let rad_m = if is_intersection_query { 8_000.0 } else { 6_000.0 };
                    let dilate_ctr = if is_intersection_query {
                        interp.focus.approx_center().or(narrow_center_pt)
                    } else {
                        narrow_center_pt.or_else(|| interp.focus.approx_center())
                    };
                    if let Some((cla, clo)) = dilate_ctr {
                        let dilated = footprint_to_ranges(&cover_point(cla, clo, rad_m, 8));
                        scan_pages(&dilated, max_chunks, 32, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                        if is_intersection_query && amr_loaded && hids_ord.is_empty() {
                            let wide = footprint_to_ranges(&cover_point(cla, clo, 25_000.0, 12));
                            scan_pages(&wide, max_chunks, 32, &mut hids_ord, &mut hids_seen, &mut amr_loaded)?;
                        }
                    }
                }
            }
        }
    }

    let hid_cap = if is_street_attr && interp.focus_area_sr < 5.0e-3 { 80 } else { 64 };
    hids_ord.truncate(hid_cap);
    Ok((hids_ord, amr_loaded))
}

fn plan_focus_expansion(
    qctx: &SearchQueryCtx<'_>,
    root: &ShardRoot,
    interp_entities: &[(Interp, Vec<Vec<u32>>)],
    amrs: &[MatchedAmr],
    admin_hints: &[(f64, f64)],
) -> (Vec<u64>, Option<(f64, f64)>, bool) {
    let SearchQueryCtx {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
        focus_pt,
        ..
    } = *qctx;
    let mut focus_expansion_cells: Vec<u64> = Vec::new();
    let mut focus_expansion_center: Option<(f64, f64)> = None;
    let mut focus_expansion_is_address = false;
    let first_comma_tok = first_clause_break(clause_break_mask);

    let rescue_pair: Option<(&Interp, u64)> = interp_entities
        .iter()
        .filter(|(i, _)| i.focus_area_sr < 5.0e-3 && i.focus.cells().len() <= 48)
        .map(|(i, vecs)| (i, verified_interp_mask(i, vecs, amrs, true)))
        .find(|&(_, vm)| global_query_zip_mask != 0 && (vm & global_query_zip_mask) != 0)
        .or_else(|| {
            interp_entities
                .iter()
                .filter(|(i, _)| i.focus_area_sr < 5.0e-3 && i.focus.cells().len() <= 48)
                .map(|(i, vecs)| (i, verified_interp_mask(i, vecs, amrs, true)))
                .find(|&(_, vm)| vm != 0)
        })
        .or_else(|| {
            (!admin_hints.is_empty() || first_comma_tok >= 2)
                .then(|| {
                    interp_entities
                        .iter()
                        .filter(|(i, _)| i.focus_area_sr < 2.5e-2)
                        .map(|(i, vecs)| (i, verified_interp_mask(i, vecs, amrs, true)))
                        .find(|&(_, vm)| vm != 0)
                })
                .flatten()
        });

    if let Some((top, top_verified_mask)) = rescue_pair {
        let mut hn_cover_mask = 0u64;
        for &ai in &top.amr_indices {
            let amr = &amrs[ai];
            if (amr.mask & top_verified_mask) == 0 {
                continue;
            }
            let row = &amr.row;
            let is_tiny_non_street_poi = !attr_has_street_suffix(&row.norm)
                && !row.norm.bytes().all(|b| b.is_ascii_digit())
                && row.entity_count <= 20
                && row.footprint.area_steradians() < 2.0e-7;
            let is_non_postal_digit_poi = (amr.mask & global_query_zip_mask) == 0
                && !attr_has_street_suffix(&row.norm)
                && row.norm.bytes().any(|b| b.is_ascii_digit())
                && row.footprint.area_steradians() < 5.0e-5;
            if !is_tiny_non_street_poi && !is_non_postal_digit_poi {
                hn_cover_mask |= amr.mask;
            }
        }
        let unmapped_hns = extract_unmapped_house_numbers(tokens, hn_cover_mask | unit_mask);
        let eff_verified_mask = if !unmapped_hns.is_empty() {
            hn_cover_mask
        } else {
            top_verified_mask
        };
        let post_comma_center_with_area = if unmapped_hns.is_empty() && first_comma_tok >= 2 {
            let pick_post = |amrs_iter: &mut dyn Iterator<Item = &MatchedAmr>| {
                amrs_iter
                    .filter(|a| {
                        let area = a.row.footprint.area_steradians();
                        a.start >= first_comma_tok
                            && !a.row.norm.bytes().all(|b| b.is_ascii_digit())
                            && !attr_has_street_suffix(&a.row.norm)
                            && area < 2.5e-3
                            && (area >= 2.0e-8 || a.row.entity_count >= 15)
                    })
                    .min_by(|a, b| {
                        a.row
                            .footprint
                            .area_steradians()
                            .total_cmp(&b.row.footprint.area_steradians())
                    })
                    .and_then(|a| {
                        a.row
                            .footprint
                            .approx_center()
                            .map(|pt| (a.row.footprint.area_steradians(), pt))
                    })
            };
            pick_post(&mut top.amr_indices.iter().map(|&ai| &amrs[ai])).or_else(|| {
                pick_post(
                    &mut interp_entities
                        .iter()
                        .take(3)
                        .flat_map(|(it, _)| it.amr_indices.iter())
                        .map(|&ai| &amrs[ai]),
                )
            })
        } else {
            None
        };
        let post_comma_center =
            match (post_comma_center_with_area, admin_hints.first().copied()) {
                (Some((area, _)), Some(hint)) if area >= 2.5e-5 => Some(hint),
                (Some((_, pt)), _) => Some(pt),
                (None, _) => None,
            };
        let max_area = if !unmapped_hns.is_empty() {
            if global_query_zip_mask == 0 && !admin_hints.is_empty() { 2.5e-2 } else { 2.5e-3 }
        } else if !admin_hints.is_empty() || post_comma_center.is_some() || focus_pt.is_some() {
            2.5e-2
        } else {
            5.0e-4
        };
        let top_has_exact_street = top
            .amr_indices
            .iter()
            .any(|&ai| amrs[ai].exact && attr_has_street_suffix(&amrs[ai].row.norm));
        let mut query_postcode_tok_mask = 0u64;
        if top_has_exact_street
            && (top_verified_mask & global_query_zip_mask) != 0
            && !qctx.query_postcodes.is_empty()
        {
            for (i, t) in tokens.iter().enumerate() {
                if i >= 64 {
                    break;
                }
                let tl = t.to_ascii_lowercase();
                if qctx.query_postcodes.iter().any(|p| p == &tl) {
                    query_postcode_tok_mask |= 1u64 << i;
                }
                if let Some(next) = tokens.get(i + 1) {
                    let pair = format!("{tl}{}", next.to_ascii_lowercase());
                    if qctx.query_postcodes.iter().any(|p| p == &pair) {
                        query_postcode_tok_mask |= 1u64 << i;
                        if i + 1 < 64 {
                            query_postcode_tok_mask |= 1u64 << (i + 1);
                        }
                    }
                }
            }
        }
        let unmatched_words = if top.focus_area_sr < max_area {
            tokens
                .iter()
                .enumerate()
                .filter(|&(i, t)| {
                    i < 64
                        && ((eff_verified_mask | unit_mask | query_postcode_tok_mask) & (1u64 << i))
                            == 0
                        && !unmapped_hns.iter().any(|(hi, _)| *hi == i)
                        && !is_zip_plus4_extension(tokens, i)
                        && !texspace_text::is_stopword(t)
                        && t.chars().any(|c| c.is_alphabetic())
                })
                .count()
        } else {
            0
        };
        let no_hn_street_postcode_rescue = unmapped_hns.is_empty()
            && global_query_zip_mask != 0
            && (top_verified_mask & global_query_zip_mask) != 0
            && unmatched_words > 0
            && !top_has_exact_street
            && tokens
                .iter()
                .any(|t| is_bare_street_affix(t) || attr_has_street_suffix(t));
        let comma_poi_local_branch_probe = unmapped_hns.is_empty()
            && first_comma_tok >= 2
            && (post_comma_center.is_some() || focus_pt.is_some())
            && top.focus_area_sr < max_area
            && !tokens
                .iter()
                .take(first_comma_tok)
                .any(|t| t.bytes().any(|b| b.is_ascii_digit()) || is_bare_street_affix(t));
        let split_venue_probe = unmapped_hns.is_empty()
            && !top_has_exact_street
            && top.amr_indices.len() >= 2
            && top.focus_area_sr < 5.0e-4
            && !tokens
                .iter()
                .any(|t| t.bytes().any(|b| b.is_ascii_digit()) || is_bare_street_affix(t));
        let airport_focus_probe = query_mentions_airport(tokens)
            && unmapped_hns.is_empty()
            && top.focus_area_sr < max_area;

        if unmatched_words > 0
            || comma_poi_local_branch_probe
            || split_venue_probe
            || airport_focus_probe
        {
            focus_expansion_is_address = !unmapped_hns.is_empty() || no_hn_street_postcode_rescue;
            let loc_center_with_area = top
                .amr_indices
                .iter()
                .map(|&ai| &amrs[ai])
                .filter(|a| {
                    let area = a.row.footprint.area_steradians();
                    (a.mask & top_verified_mask) != 0
                        && !a.row.norm.bytes().all(|b| b.is_ascii_digit())
                        && (!attr_has_street_suffix(&a.row.norm)
                            || (!focus_expansion_is_address && area < 5.0e-5))
                        && area < 1.5e-3
                        && (!focus_expansion_is_address
                            || area >= 2.0e-7
                            || a.row.entity_count >= 15)
                })
                .min_by(|a, b| {
                    a.row
                        .footprint
                        .area_steradians()
                        .total_cmp(&b.row.footprint.area_steradians())
                })
                .and_then(|a| {
                    a.row
                        .footprint
                        .approx_center()
                        .map(|pt| (a.row.footprint.area_steradians(), pt))
                });
            let pc_center_with_area = if focus_expansion_is_address && global_query_zip_mask != 0 {
                top.amr_indices
                    .iter()
                    .map(|&ai| &amrs[ai])
                    .filter(|a| {
                        (a.mask & top_verified_mask) != 0
                            && (a.mask & global_query_zip_mask) != 0
                            && a.row.footprint.area_steradians() < 2.5e-5
                    })
                    .min_by(|a, b| {
                        a.row
                            .footprint
                            .area_steradians()
                            .total_cmp(&b.row.footprint.area_steradians())
                    })
                    .and_then(|a| {
                        a.row
                            .footprint
                            .approx_center()
                            .map(|pt| (a.row.footprint.area_steradians(), pt))
                    })
            } else {
                None
            };
            let loc_center = match (loc_center_with_area, pc_center_with_area) {
                (Some((la_sr, loc_pt)), Some((pc_sr, pc_pt))) => {
                    let keep_compact_village = pc_sr >= 2.0e-6
                        && la_sr < 1.5e-5
                        && la_sr < pc_sr
                        && haversine_meters(loc_pt.0, loc_pt.1, pc_pt.0, pc_pt.1) <= 4_000.0;
                    Some(if keep_compact_village { loc_pt } else { pc_pt })
                }
                (Some((_, pt)), None) | (None, Some((_, pt))) => Some(pt),
                (None, None) => None,
            };
            let (center, rad_m) = if focus_expansion_is_address {
                let r = if top.focus_area_sr > 1.0e-5 { 8_000.0 } else { 5_500.0 };
                (
                    loc_center
                        .or_else(|| admin_hints.first().copied())
                        .or_else(|| top.focus.approx_center()),
                    r,
                )
            } else {
                (
                    focus_pt
                        .or(post_comma_center)
                        .or_else(|| admin_hints.first().copied())
                        .or_else(|| top.focus.approx_center()),
                    14_000.0,
                )
            };
            focus_expansion_center = center;
            if let Some((la, lo)) = center {
                for &c in cover_point(la, lo, rad_m, 10).cells() {
                    if !focus_expansion_cells.contains(&c) {
                        focus_expansion_cells.push(c);
                    }
                }
            }
            if let Some((_, (pla, plo))) = pc_center_with_area {
                if center.is_none_or(|(la, lo)| haversine_meters(la, lo, pla, plo) > 1_500.0) {
                    for &c in cover_point(pla, plo, 4_000.0, 6).cells() {
                        if !focus_expansion_cells.contains(&c) {
                            focus_expansion_cells.push(c);
                        }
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

    // Viewport-focused local place/brand expansion when `focus_pt` is set on short queries.
    if focus_expansion_cells.is_empty() {
        if let Some((fla, flo)) = focus_pt {
            let in_shard = fla >= root.min_lat - 0.1
                && fla <= root.max_lat + 0.1
                && flo >= root.min_lon - 0.1
                && flo <= root.max_lon + 0.1;
            let has_digit = tokens.iter().any(|t| t.bytes().any(|b| b.is_ascii_digit()));
            if in_shard && tokens.len() <= 3 && !has_digit && !attr_has_street_suffix(&tokens.join(" "))
            {
                focus_expansion_is_address = false;
                focus_expansion_center = Some((fla, flo));
                for &c in cover_point(fla, flo, 6_000.0, 8).cells() {
                    if !focus_expansion_cells.contains(&c) {
                        focus_expansion_cells.push(c);
                    }
                }
            }
        }
    }
    (
        focus_expansion_cells,
        focus_expansion_center,
        focus_expansion_is_address,
    )
}

/// Stage 4: Run TEXSPACE S2 CellUnion DFS per shard and materialize entities per AMR.
pub(super) fn stage_plan_interps(
    qctx: &SearchQueryCtx<'_>,
    roots: &[(String, Arc<ShardRoot>)],
    shard_attr_hits: &[Vec<MatchedAmr>],
    shard_macros: &[Arc<Vec<TxgAdmin>>],
    shard_admin_hints: &[Vec<(f64, f64)>],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<ShardInterpPlan>> {
    let SearchQueryCtx {
        global_query_zip_mask,
        is_intersection_query,
        focus_pt,
        ..
    } = *qctx;
    let mut shard_plans: Vec<ShardInterpPlan> = Vec::with_capacity(roots.len());
    for (si, ((sp, root), amrs)) in roots.iter().zip(shard_attr_hits.iter()).enumerate() {
        let admin_hints = shard_admin_hints.get(si).map(Vec::as_slice).unwrap_or(&[]);
        let macros_arc = shard_macros.get(si).cloned();
        let macro_idx = macros_arc
            .as_ref()
            .map(|m| cache.get_or_build_macro_index(m));
        let all_interps = run_texspace_dfs(amrs, 24);
        let mut interps = all_interps.clone();
        let best_cov = interps.first().map(|i| i.mask.count_ones()).unwrap_or(0);
        let has_query_digit = qctx
            .tokens
            .iter()
            .any(|t| t.bytes().any(|b| b.is_ascii_digit()));
        let top_is_exact_major_macro = !has_query_digit
            && qctx.tokens.len() <= 3
            && best_cov == qctx.tokens.len() as u32
            && interps.first().is_some_and(|top| {
                top.amr_indices.len() == 1
                    && amrs[top.amr_indices[0]].exact
                    && macros_arc.as_ref().zip(macro_idx.as_ref()).is_some_and(
                        |(mvec, midx)| {
                            midx.exact
                                .get(amrs[top.amr_indices[0]].row.norm.as_str())
                                .is_some_and(|idxs| {
                                    idxs.iter().any(|&mi| {
                                        mvec.get(mi).is_some_and(|adm| {
                                            is_macro_admin_layer(adm.layer) && adm.pop_q8 >= 225
                                        })
                                    })
                                })
                        },
                    )
            });
        if best_cov > 0 {
            let min_cov = if top_is_exact_major_macro {
                best_cov
            } else if best_cov >= 3 {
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
                    || (!top_has_street && has_street_amr && i.mask.count_ones() + 2 >= best_cov)
                    || (best_zip_cov > 0
                        && (i.mask & global_query_zip_mask) != 0
                        && i.mask.count_ones() >= best_zip_cov)
            });
            interps.truncate(10);
        }

        let mut entity_ids: BTreeSet<u32> = BTreeSet::new();
        let mut interp_entities: Vec<(Interp, Vec<Vec<u32>>)> = Vec::new();
        let mut idx_pos = 0usize;
        let mut added_phantom_backups = false;
        while idx_pos < interps.len() {
            let interp = interps[idx_pos].clone();
            idx_pos += 1;
            let focus_ranges = footprint_to_ranges(&interp.focus);
            let local_range_tiers: Vec<Vec<(u64, u64)>> = focus_pt
                .map(|(fla, flo)| {
                    [1_500.0_f64, 6_000.0_f64, 25_000.0_f64]
                        .into_iter()
                        .filter_map(|rad_m| {
                            let inter_fp = interp.focus.intersect(&cover_point(fla, flo, rad_m, 10));
                            (!inter_fp.is_empty()).then(|| footprint_to_ranges(&inter_fp))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let narrow_center_pt = if focus_pt.is_none() && interp.amr_indices.len() >= 2 {
                let narrow_with_area = interp
                    .amr_indices
                    .iter()
                    .map(|&ai| &amrs[ai])
                    .filter(|a| {
                        let area = a.row.footprint.area_steradians();
                        !attr_has_street_suffix(&a.row.norm)
                            && area < 5.0e-4
                            && (area >= 2.0e-8 || a.row.entity_count >= 15)
                    })
                    .min_by(|a, b| {
                        a.row
                            .footprint
                            .area_steradians()
                            .total_cmp(&b.row.footprint.area_steradians())
                    })
                    .and_then(|a| {
                        a.row
                            .footprint
                            .approx_center()
                            .map(|pt| (a.row.footprint.area_steradians(), pt))
                    });
                // Resolve exact major-city `LAYER_LOCALITY | LAYER_MACROHOOD` centroid directly from
                // in-RAM `ADMIN_NAMES` for street queries so megacities sharing a name with their
                // state/region (huge AMR footprint `>= 5e-4`) always materialize downtown street
                // segments first without biasing non-street landmark queries toward small towns.
                let interp_has_street = interp
                    .amr_indices
                    .iter()
                    .any(|&ai| attr_has_street_suffix(&amrs[ai].row.norm));
                let is_near_focus = |pt: (f64, f64)| -> bool {
                    interp
                        .focus
                        .overlaps(&cover_point(pt.0, pt.1, 25_000.0, 4))
                };
                let macro_loc_pt: Option<(f64, f64)> = if interp_has_street {
                    macros_arc.as_ref().zip(macro_idx.as_ref()).and_then(|(mvec, midx)| {
                        let mut best: Option<(u8, u8, (f64, f64))> = None;
                        for &ai in &interp.amr_indices {
                            let norm = amrs[ai].row.norm.as_str();
                            if attr_has_street_suffix(norm) {
                                continue;
                            }
                            if let Some(idxs) = midx.exact.get(norm) {
                                for &mi in idxs {
                                    if let Some(adm) = mvec.get(mi) {
                                        if adm.pop_q8 >= 190
                                            && matches!(adm.layer, LAYER_LOCALITY | LAYER_MACROHOOD)
                                            && is_near_focus((adm.lat, adm.lon))
                                        {
                                            let l_rank = if adm.layer == LAYER_LOCALITY { 2 } else { 1 };
                                            let key = (l_rank, adm.pop_q8);
                                            if best.is_none_or(|(br, bp, _)| key > (br, bp)) {
                                                best = Some((l_rank, adm.pop_q8, (adm.lat, adm.lon)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        best.map(|(_, _, pt)| pt)
                    })
                } else {
                    None
                };
                let best_hint = macro_loc_pt.or_else(|| {
                    admin_hints
                        .iter()
                        .copied()
                        .find(|&pt| is_near_focus(pt))
                });
                match (narrow_with_area, best_hint) {
                    (Some((area, _)), Some(hint)) if area >= 2.5e-5 => Some(hint),
                    (Some((_, pt)), _) => Some(pt),
                    (None, hint) => hint,
                }
            } else if top_is_exact_major_macro
                && interp.amr_indices.len() == 1
                && local_range_tiers.is_empty()
            {
                macros_arc.as_ref().zip(macro_idx.as_ref()).and_then(|(mvec, midx)| {
                    let norm = amrs[interp.amr_indices[0]].row.norm.as_str();
                    midx.exact.get(norm).and_then(|idxs| {
                        idxs.iter()
                            .filter_map(|&mi| mvec.get(mi))
                            .filter(|adm| is_macro_admin_layer(adm.layer) && adm.pop_q8 >= 225)
                            .max_by_key(|adm| {
                                let loc_pref = if adm.layer == LAYER_LOCALITY { 1u8 } else { 0u8 };
                                (adm.pop_q8, loc_pref)
                            })
                            .map(|adm| (adm.lat, adm.lon))
                    })
                })
            } else {
                None
            };
            let narrow_amr_tiers: Vec<Vec<(u64, u64)>> = narrow_center_pt
                .map(|(ala, alo)| {
                    [3_000.0_f64, 12_000.0_f64]
                        .into_iter()
                        .filter_map(|rad_m| {
                            let inter_fp = interp.focus.intersect(&cover_point(ala, alo, rad_m, 8));
                            (!inter_fp.is_empty()).then(|| footprint_to_ranges(&inter_fp))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let has_narrow_amr = interp_has_narrow_amr(&interp, amrs);
            let mctx = MaterializeCtx {
                interp: &interp,
                amrs,
                has_narrow_amr,
                is_intersection_query,
                is_major_macro_single: top_is_exact_major_macro && interp.amr_indices.len() == 1,
                focus_ranges: &focus_ranges,
                local_range_tiers: &local_range_tiers,
                narrow_center_pt,
                narrow_amr_tiers: &narrow_amr_tiers,
            };
            let mut per_amr_vecs: Vec<Vec<u32>> = Vec::with_capacity(interp.amr_indices.len());
            let mut all_loaded = true;
            for &ai in &interp.amr_indices {
                let (vec_hids, amr_loaded) =
                    materialize_amr_postings(sp, root, &mctx, ai, cache, missing)?;
                if !amr_loaded {
                    all_loaded = false;
                }
                for &hid in &vec_hids {
                    entity_ids.insert(hid);
                }
                per_amr_vecs.push(vec_hids);
            }
            if all_loaded {
                interp_entities.push((interp, per_amr_vecs));
            }
            // Phantom-overlap recovery: if a street AMR materialized 0 entities inside a tight
            // sub-locality overlap, materialize up to 2 wider-focus street interpretations.
            if idx_pos == interps.len() && !added_phantom_backups && best_cov >= 4 {
                added_phantom_backups = true;
                let has_materialized_street = interp_entities.iter().any(|(it, vecs)| {
                    it.amr_indices
                        .iter()
                        .zip(vecs.iter())
                        .any(|(&ai, hids)| !hids.is_empty() && attr_has_street_suffix(&amrs[ai].row.norm))
                });
                let has_phantom_street = !has_materialized_street
                    && interp_entities.iter().any(|(it, vecs)| {
                        it.amr_indices
                            .iter()
                            .zip(vecs.iter())
                            .any(|(&ai, hids)| hids.is_empty() && attr_has_street_suffix(&amrs[ai].row.norm))
                    });
                if has_phantom_street {
                    let mut added = 0usize;
                    for cand in &all_interps {
                        if cand.mask.count_ones() + 3 < best_cov
                            || !cand
                                .amr_indices
                                .iter()
                                .any(|&ai| attr_has_street_suffix(&amrs[ai].row.norm))
                            || interps.iter().any(|x| x.amr_indices == cand.amr_indices)
                        {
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

        let (focus_expansion_cells, focus_expansion_center, focus_expansion_is_address) =
            plan_focus_expansion(qctx, root, &interp_entities, amrs, admin_hints);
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

/// Build merged Hilbert-ID ranges `[lo, hi]` covering all `ent_fences` intersecting `cells`.
fn build_ent_hid_ranges(ent_fences: &[EntFence], cells: &[u64]) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    let n_ef = ent_fences.len();
    for &c in cells {
        let cid = CellId(c);
        let rmin = cid.range_min().0;
        let rmax = cid.range_max().0;
        let mut i = ent_fences.partition_point(|f| f.last_s2_cell < rmin);
        while i < n_ef && ent_fences[i].first_s2_cell <= rmax {
            let lo = ent_fences[i].first_hilbert_id;
            let hi = ent_fences
                .get(i + 1)
                .map(|nxt| nxt.first_hilbert_id.saturating_sub(1))
                .unwrap_or(u32::MAX);
            ranges.push((lo, hi));
            i += 1;
        }
    }
    ranges.sort_unstable_by_key(|&(lo, _)| lo);
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (lo, hi) in ranges {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1.saturating_add(1) {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    merged
}

/// Unified IDF-weighted posting intersection & `ENTS` block selection shared by `POI_TOK` and `ST_TOK`!
fn select_tok_matched_hids(
    root: &ShardRoot,
    loaded_blocks: &[(String, Arc<Vec<PoiTokRow>>)],
    s2_cells: &[u64],
    cfg: TokSelectCfg,
    mut df_out: Option<&mut HashMap<String, usize>>,
    needed_ent_fences: &mut Vec<EntFence>,
) -> HashSet<u32> {
    let TokSelectCfg {
        eff_focus_center,
        fuzzy_is_street,
        max_hids,
        max_blocks,
    } = cfg;
    let merged_ranges = build_ent_hid_ranges(&root.ent_fences, s2_cells);
    if merged_ranges.is_empty() {
        return HashSet::new();
    }
    let core_ranges = eff_focus_center
        .map(|(cla, clo)| {
            let core_cells: Vec<u64> = cover_point(cla, clo, 3_500.0, 8).cells().to_vec();
            build_ent_hid_ranges(&root.ent_fences, &core_cells)
        })
        .unwrap_or_default();
    let in_core = |h: u32| -> bool {
        let p = core_ranges.partition_point(|&(_, hi)| hi < h);
        p < core_ranges.len() && core_ranges[p].0 <= h
    };

    let mut hid_scores: HashMap<u32, (u32, f64)> = HashMap::new();
    // Deduplicate `(tok, hid)` across all blocks probed for the same query token so multi-block
    // neighbor / transposition scans never double-count one token's IDF vote.
    let mut seen_per_tok: HashMap<&str, HashSet<u32>> = HashMap::new();
    for (tok, rows) in loaded_blocks {
        let mut matched_rows: Vec<&PoiTokRow> = Vec::new();
        let mut exact_has_local_hit = false;
        if let Ok(idx) = rows.binary_search_by(|r| r.token.as_str().cmp(tok.as_str())) {
            if let Some(df_map) = df_out.as_deref_mut() {
                df_map.insert(tok.clone(), rows[idx].hids.len());
            }
            if fuzzy_is_street {
                exact_has_local_hit = merged_ranges.iter().any(|&(lo, hi)| {
                    let p = rows[idx].hids.partition_point(|&h| h < lo);
                    p < rows[idx].hids.len() && rows[idx].hids[p] <= hi
                });
            } else {
                exact_has_local_hit = true;
            }
            matched_rows.push(&rows[idx]);
        }
        if !exact_has_local_hit && tok.chars().count() >= 5 && tok.is_ascii() {
            let max_ed = if fuzzy_is_street && tok.len() >= 8 { 2 } else { 1 };
            let cap = if fuzzy_is_street { 12 } else { 3 };
            for r in rows.iter() {
                let text_ok = r.token.starts_with(tok.as_str())
                    || (fuzzy_is_street && r.token.len() >= 5 && tok.starts_with(r.token.as_str()))
                    || (r.token.len().abs_diff(tok.len()) <= max_ed
                        && damerau_levenshtein_bounded(tok, &r.token, max_ed).is_some());
                if !text_ok {
                    continue;
                }
                if fuzzy_is_street {
                    let overlaps = merged_ranges.iter().any(|&(lo, hi)| {
                        let p = r.hids.partition_point(|&h| h < lo);
                        p < r.hids.len() && r.hids[p] <= hi
                    });
                    if !overlaps {
                        continue;
                    }
                }
                matched_rows.push(r);
                if matched_rows.len() >= cap {
                    break;
                }
            }
        }
        if matched_rows.is_empty() {
            continue;
        }
        let seen_this_tok = seen_per_tok.entry(tok.as_str()).or_default();
        for row in matched_rows {
            let w = ((20_000.0 / (row.hids.len() as f64 + 1.0)).ln()).max(0.25);
            for &(lo, hi) in &merged_ranges {
                let mut p = row.hids.partition_point(|&h| h < lo);
                while p < row.hids.len() && row.hids[p] <= hi {
                    let h = row.hids[p];
                    if seen_this_tok.insert(h) {
                        hid_scores
                            .entry(h)
                            .and_modify(|e| {
                                e.0 += 1;
                                e.1 += w;
                            })
                            .or_insert((1, w));
                    }
                    p += 1;
                }
            }
        }
    }
    if hid_scores.is_empty() {
        return HashSet::new();
    }
    let mut ranked_hids: Vec<(u32, i32, bool, f64, u32)> = hid_scores
        .into_iter()
        .map(|(h, (cnt, w))| (h, (w * 4.0).round() as i32, in_core(h), w, cnt))
        .collect();
    ranked_hids.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| b.4.cmp(&a.4))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut added_blocks = 0usize;
    let mut tok_block_offs: HashSet<u64> = HashSet::new();
    let mut hit_hids: HashSet<u32> = HashSet::new();
    for (hid, _, _, _, _) in ranked_hids.into_iter().take(max_hids) {
        if let Some(ef) = root.find_ent_block_by_id(hid) {
            let is_new = tok_block_offs.insert(ef.block.offset);
            if is_new && added_blocks >= max_blocks {
                tok_block_offs.remove(&ef.block.offset);
                continue;
            }
            if is_new {
                added_blocks += 1;
                if !needed_ent_fences
                    .iter()
                    .any(|x| x.block.offset == ef.block.offset)
                {
                    needed_ent_fences.push(ef);
                }
            }
            hit_hids.insert(hid);
        }
    }
    hit_hids
}

fn resolve_exact_anchor_center(
    plan: &ShardInterpPlan,
    amrs: &[MatchedAmr],
    plan_ent_map: &HashMap<u32, TxgEntity>,
    clause_break_mask: u64,
    global_query_zip_mask: u64,
) -> Option<(f64, f64)> {
    if plan_ent_map.is_empty() {
        return None;
    }
    let first_comma_tok = first_clause_break(clause_break_mask);
    let mut best_anchor: Option<(f64, f64, f64)> = None;
    let iter_limit = if plan.focus_expansion_is_address { 1 } else { 4 };
    for (it, per_amr) in plan.interp_entities.iter().take(iter_limit) {
        for (&ai, hids) in it.amr_indices.iter().zip(per_amr.iter()) {
            let amr = &amrs[ai];
            if !amr.exact
                || (plan.focus_expansion_is_address
                    && global_query_zip_mask != 0
                    && (amr.mask & global_query_zip_mask) == 0)
                || (!plan.focus_expansion_is_address
                    && first_comma_tok >= 2
                    && amr.start < first_comma_tok)
            {
                continue;
            }
            for hid in hids {
                if let Some(e) = plan_ent_map.get(hid) {
                    let layer_rank = match e.layer {
                        LAYER_POSTALCODE => {
                            if plan.focus_expansion_is_address { 40.0 } else { 26.0 }
                        }
                        LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD => {
                            if plan.focus_expansion_is_address { 15.0 } else { 24.0 }
                        }
                        LAYER_MACROHOOD => 22.0,
                        LAYER_LOCALITY => 20.0,
                        _ => continue,
                    };
                    let score_r = layer_rank + e.popularity() * 12.0;
                    if best_anchor.is_none_or(|(_, _, prev)| score_r > prev) {
                        best_anchor = Some((e.lat, e.lon, score_r));
                    }
                }
            }
        }
        if best_anchor.is_some() {
            break;
        }
    }
    best_anchor.map(|(la, lo, _)| (la, lo))
}

fn probe_poi_tok_index(
    qctx: &SearchQueryCtx<'_>,
    sctx: &ShardStageCtx<'_>,
    probe: TokProbeState,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
    needed_ent_fences: &mut Vec<EntFence>,
) -> Result<(HashSet<u32>, HashMap<String, usize>, bool)> {
    let TokProbeState {
        eff_focus_center,
        exact_anchor_center,
        any_plan_ent_missing,
    } = probe;
    let SearchQueryCtx {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
        ..
    } = *qctx;
    let ShardStageCtx {
        sp,
        root,
        plan,
        amrs,
    } = *sctx;
    let mut poi_tok_df: HashMap<String, usize> = HashMap::new();
    let first_comma_tok = first_clause_break(clause_break_mask);
    let leading_named_clause = first_comma_tok >= 2
        && tokens
            .first()
            .is_some_and(|t| !t.bytes().all(|b| b.is_ascii_digit()))
        && tokens[..first_comma_tok]
            .iter()
            .filter(|t| {
                t.chars().count() >= 3
                    && !t.bytes().all(|b| b.is_ascii_digit())
                    && !texspace_text::is_stopword(t)
                    && !is_bare_street_affix(t)
            })
            .count()
            >= 2;
    let mut top_covered_mask = unit_mask | global_query_zip_mask;
    if let Some((top_interp, _)) = plan.interp_entities.first() {
        for &ai in &top_interp.amr_indices {
            let amr = &amrs[ai];
            let area = amr.row.footprint.area_steradians();
            if amr.exact
                && (area >= 2.0e-7
                    || amr.row.entity_count >= 15
                    || attr_has_street_suffix(&amr.row.norm))
            {
                top_covered_mask |= amr.mask;
            }
        }
    }
    let uncovered_after_top = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            (i >= 64 || (top_covered_mask & (1u64 << i)) == 0)
                && t.chars().count() >= 3
                && !t.bytes().all(|b| b.is_ascii_digit())
                && !texspace_text::is_stopword(t)
                && !is_bare_street_affix(t)
        })
        .count();
    let run_poi_tok = !root.poi_tok_fences.is_empty()
        && (!plan.focus_expansion_cells.is_empty() || plan.focus_expansion_center.is_some())
        && (!plan.focus_expansion_is_address
            || !tokens.iter().any(|t| is_bare_street_affix(t))
            || leading_named_clause
            || uncovered_after_top >= 2);
    if !run_poi_tok {
        return Ok((HashSet::new(), poi_tok_df, false));
    }

    let first_clause_is_addr = first_comma_tok >= 1
        && tokens[..first_comma_tok].iter().any(|t| {
            t.bytes().any(|b| b.is_ascii_digit())
                || is_bare_street_affix(t)
                || attr_has_street_suffix(t)
        });
    let is_airport_q = query_mentions_airport(tokens);
    let mut exclude_mask = unit_mask | global_query_zip_mask;
    if first_comma_tok >= 1 && (!plan.focus_expansion_is_address || !first_clause_is_addr) {
        for idx in first_comma_tok..tokens.len().min(64) {
            exclude_mask |= 1u64 << idx;
        }
    } else if !(is_airport_q && !plan.focus_expansion_is_address) {
        if let Some((top_interp, _)) = plan.interp_entities.first() {
            for &ai in &top_interp.amr_indices {
                let amr = &amrs[ai];
                let area = amr.row.footprint.area_steradians();
                let is_broad_container = if plan.focus_expansion_is_address {
                    area >= 2.0e-7
                        || amr.row.entity_count >= 15
                        || attr_has_street_suffix(&amr.row.norm)
                } else {
                    area >= 1.0e-4
                };
                if amr.exact && is_broad_container {
                    exclude_mask |= amr.mask;
                }
            }
        }
    }

    let mut cand_toks: Vec<(bool, usize, String)> = Vec::new();
    let push_cand = |out: &mut Vec<(bool, usize, String)>, is_pre: bool, tok: String| {
        let cl = tok.chars().count();
        if !out.iter().any(|(_, _, x)| x == &tok) {
            out.push((is_pre, cl, tok));
        }
    };
    for (idx, t) in tokens.iter().enumerate() {
        if idx < 64 && (exclude_mask & (1u64 << idx)) != 0 {
            continue;
        }
        let is_pre = first_comma_tok >= 1 && idx < first_comma_tok;
        if let Some(exp) = expand_poi_abbrev(t) {
            push_cand(&mut cand_toks, is_pre, exp.to_string());
        }
        for poi_t in crate::v4::extract_poi_index_tokens(t) {
            push_cand(&mut cand_toks, is_pre, poi_t);
        }
    }
    if cand_toks.is_empty()
        && !plan.focus_expansion_is_address
        && qctx.focus_pt.is_some()
        && tokens.len() <= 3
    {
        for (idx, t) in tokens.iter().enumerate() {
            let is_pre = first_comma_tok >= 1 && idx < first_comma_tok;
            if let Some(exp) = expand_poi_abbrev(t) {
                push_cand(&mut cand_toks, is_pre, exp.to_string());
            }
            for poi_t in crate::v4::extract_poi_index_tokens(t) {
                push_cand(&mut cand_toks, is_pre, poi_t);
            }
        }
    }
    cand_toks.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    cand_toks.truncate(10);
    if cand_toks.is_empty() {
        return Ok((HashSet::new(), poi_tok_df, false));
    }

    let mut loaded_blocks: Vec<(String, Arc<Vec<PoiTokRow>>)> = Vec::with_capacity(cand_toks.len());
    let mut any_tok_missing = false;
    for (is_pre, _, tok) in &cand_toks {
        let mut exact_cnt = 0usize;
        let mut seen_tok_blocks: HashSet<u64> = HashSet::new();
        if let Some(f) = root.find_poi_tok_block(tok) {
            seen_tok_blocks.insert(f.block.offset);
            if let Some(rows) = cache.get_shard_poi_tok_block(sp, root.compression, f.block, missing)?
            {
                exact_cnt = rows
                    .binary_search_by(|r| r.token.as_str().cmp(tok.as_str()))
                    .ok()
                    .map(|idx| rows[idx].hids.len())
                    .unwrap_or(0);
                loaded_blocks.push((tok.clone(), rows));
            } else {
                any_tok_missing = true;
            }
        }
        if (*is_pre || tokens.len() <= 4) && exact_cnt <= 2 && tok.chars().count() >= 5 {
            for nf in find_neighbor_str_fences(&root.poi_tok_fences, tok).into_iter().take(2) {
                if seen_tok_blocks.insert(nf.block.offset) {
                    if let Some(rows) =
                        cache.get_shard_poi_tok_block(sp, root.compression, nf.block, missing)?
                    {
                        loaded_blocks.push((tok.clone(), rows));
                    } else {
                        any_tok_missing = true;
                    }
                }
            }
        }
    }
    if any_tok_missing || any_plan_ent_missing {
        return Ok((HashSet::new(), poi_tok_df, true));
    }
    if loaded_blocks.is_empty() {
        return Ok((HashSet::new(), poi_tok_df, false));
    }

    let poi_rad_m = if plan.focus_expansion_is_address {
        8_500.0
    } else if is_airport_q {
        60_000.0
    } else {
        26_000.0
    };
    let mut s2_cells: Vec<u64> = Vec::with_capacity(32);
    if let Some((cla, clo)) = eff_focus_center {
        push_unique_cells(&mut s2_cells, cover_point(cla, clo, poi_rad_m, 12).cells());
    }
    if let Some((ela, elo)) = exact_anchor_center {
        if eff_focus_center
            .is_none_or(|(cla, clo)| haversine_meters(cla, clo, ela, elo) > 4_000.0)
        {
            push_unique_cells(&mut s2_cells, cover_point(ela, elo, poi_rad_m, 12).cells());
        }
    }
    let exp_cells = &plan.focus_expansion_cells[..plan.focus_expansion_cells.len().min(24)];
    push_unique_cells(&mut s2_cells, exp_cells);
    let max_poi_hids = if plan.focus_expansion_is_address { 40 } else { 96 };
    let max_poi_blocks = if plan.focus_expansion_is_address { 10 } else { 24 };
    let hits = select_tok_matched_hids(
        root,
        &loaded_blocks,
        &s2_cells,
        TokSelectCfg {
            eff_focus_center,
            fuzzy_is_street: false,
            max_hids: max_poi_hids,
            max_blocks: max_poi_blocks,
        },
        Some(&mut poi_tok_df),
        needed_ent_fences,
    );
    let resolved = qctx.focus_pt.is_some()
        && !plan.focus_expansion_is_address
        && (!poi_tok_df.is_empty() || !hits.is_empty());
    Ok((hits, poi_tok_df, resolved))
}

fn probe_st_tok_index(
    qctx: &SearchQueryCtx<'_>,
    sctx: &ShardStageCtx<'_>,
    probe: TokProbeState,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
    needed_ent_fences: &mut Vec<EntFence>,
) -> Result<HashSet<u32>> {
    let TokProbeState {
        eff_focus_center,
        any_plan_ent_missing,
        ..
    } = probe;
    let SearchQueryCtx {
        tokens,
        unit_mask,
        global_query_zip_mask,
        ..
    } = *qctx;
    let ShardStageCtx {
        sp,
        root,
        plan,
        amrs,
    } = *sctx;
    let has_no_hn_city_street_affix = !plan.focus_expansion_is_address
        && global_query_zip_mask == 0
        && plan
            .interp_entities
            .first()
            .is_some_and(|(ti, _)| ti.focus_area_sr < 2.5e-3)
        && tokens
            .iter()
            .any(|t| is_bare_street_affix(t) || attr_has_street_suffix(t));
    let run_st_tok = !root.st_tok_fences.is_empty()
        && (plan.focus_expansion_is_address || has_no_hn_city_street_affix)
        && (!plan.focus_expansion_cells.is_empty() || plan.focus_expansion_center.is_some());
    if !run_st_tok {
        return Ok(HashSet::new());
    }

    let mut exclude_mask = unit_mask | global_query_zip_mask;
    if let Some((top_interp, _)) = plan.interp_entities.first() {
        for &ai in &top_interp.amr_indices {
            let amr = &amrs[ai];
            let area = amr.row.footprint.area_steradians();
            if amr.exact
                && !attr_has_street_suffix(&amr.row.norm)
                && (area >= 2.0e-7 || amr.row.entity_count >= 15)
            {
                exclude_mask |= amr.mask;
            }
        }
    }
    let st_hns = extract_unmapped_house_numbers(tokens, exclude_mask);
    let affix_idxs: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter_map(|(i, t)| (is_bare_street_affix(t) || attr_has_street_suffix(t)).then_some(i))
        .collect();
    let mut cand_st_toks: Vec<(bool, usize, String)> = Vec::new();
    for (idx, t) in tokens.iter().enumerate() {
        let near_street = st_hns.iter().any(|(hi, _)| hi.abs_diff(idx) <= 4)
            || affix_idxs.iter().any(|&ai| ai.abs_diff(idx) <= 4);
        let is_excl = idx < 64 && (exclude_mask & (1u64 << idx)) != 0;
        let hard_excl = idx < 64 && ((unit_mask | global_query_zip_mask) & (1u64 << idx)) != 0;
        if hard_excl || (is_excl && !near_street) {
            continue;
        }
        for st_t in crate::v4::extract_street_index_tokens(t) {
            let cl = st_t.chars().count();
            if let Some(ex) = cand_st_toks.iter_mut().find(|(_, _, x)| x == &st_t) {
                ex.0 |= near_street;
            } else {
                cand_st_toks.push((near_street, cl, st_t));
            }
        }
    }
    cand_st_toks.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    cand_st_toks.truncate(12);
    if cand_st_toks.is_empty() {
        return Ok(HashSet::new());
    }

    let mut s2_cells: Vec<u64> = Vec::with_capacity(32);
    if let Some((cla, clo)) = eff_focus_center {
        let st_rad_m = if global_query_zip_mask != 0 {
            let (pc_area_sr, has_nonfine_point_pc) = plan
                .interp_entities
                .first()
                .map(|(ti, _)| {
                    let mut max_a = 0.0f64;
                    let mut nonfine_pt = false;
                    for &ai in &ti.amr_indices {
                        let a = &amrs[ai];
                        if (a.mask & global_query_zip_mask) == 0 {
                            continue;
                        }
                        let ar = a.row.footprint.area_steradians();
                        max_a = max_a.max(ar);
                        if ar < 5.0e-7 && !is_fine_unit_postcode(&a.row.norm) {
                            nonfine_pt = true;
                        }
                    }
                    (max_a, nonfine_pt)
                })
                .unwrap_or((0.0, false));
            postcode_effective_radius_m(pc_area_sr, if has_nonfine_point_pc { 0.30 } else { 0.50 })
                .max(8_500.0)
        } else {
            12_000.0
        };
        push_unique_cells(&mut s2_cells, cover_point(cla, clo, st_rad_m, 12).cells());
    }
    let exp_cells = &plan.focus_expansion_cells[..plan.focus_expansion_cells.len().min(24)];
    push_unique_cells(&mut s2_cells, exp_cells);
    let local_hid_ranges = build_ent_hid_ranges(&root.ent_fences, &s2_cells);

    let mut loaded_blocks: Vec<(String, Arc<Vec<PoiTokRow>>)> =
        Vec::with_capacity(cand_st_toks.len());
    let mut any_st_tok_missing = false;
    for (is_near_st, _, tok) in &cand_st_toks {
        let mut exact_cnt = 0usize;
        let mut exact_has_local = false;
        let mut seen_tok_blocks: HashSet<u64> = HashSet::new();
        if let Some(f) = root.find_st_tok_block(tok) {
            seen_tok_blocks.insert(f.block.offset);
            if let Some(rows) =
                cache.get_shard_poi_tok_block(sp, root.compression, f.block, missing)?
            {
                if let Ok(idx) = rows.binary_search_by(|r| r.token.as_str().cmp(tok.as_str())) {
                    let hids = &rows[idx].hids;
                    exact_cnt = hids.len();
                    exact_has_local = local_hid_ranges.iter().any(|&(lo, hi)| {
                        let p = hids.partition_point(|&h| h < lo);
                        p < hids.len() && hids[p] <= hi
                    });
                }
                loaded_blocks.push((tok.clone(), rows));
            } else {
                any_st_tok_missing = true;
            }
        }
        if *is_near_st && (!exact_has_local || exact_cnt <= 4) && tok.chars().count() >= 5 {
            let mut extra_fences: Vec<BlockRef> = Vec::new();
            for nf in find_neighbor_str_fences(&root.st_tok_fences, tok) {
                if seen_tok_blocks.insert(nf.block.offset) {
                    extra_fences.push(nf.block);
                }
            }
            if tok.is_ascii() {
                for tv in early_transposition_variants(tok) {
                    if let Some(tf) = root.find_st_tok_block(&tv) {
                        if seen_tok_blocks.insert(tf.block.offset) {
                            extra_fences.push(tf.block);
                        }
                    }
                }
            }
            for bref in extra_fences {
                if let Some(rows) =
                    cache.get_shard_poi_tok_block(sp, root.compression, bref, missing)?
                {
                    loaded_blocks.push((tok.clone(), rows));
                } else {
                    any_st_tok_missing = true;
                }
            }
        }
    }
    if any_st_tok_missing || any_plan_ent_missing || loaded_blocks.is_empty() {
        return Ok(HashSet::new());
    }

    Ok(select_tok_matched_hids(
        root,
        &loaded_blocks,
        &s2_cells,
        TokSelectCfg {
            eff_focus_center,
            fuzzy_is_street: true,
            max_hids: 96,
            max_blocks: 24,
        },
        None,
        needed_ent_fences,
    ))
}

fn prefetch_stage6_blocks(
    qctx: &SearchQueryCtx<'_>,
    sctx: &ShardStageCtx<'_>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let SearchQueryCtx {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
        ..
    } = *qctx;
    let ShardStageCtx {
        sp,
        root,
        plan,
        amrs,
    } = *sctx;
    let mut prefetched_addr: HashSet<u64> = HashSet::new();
    let mut prefetched_admin: HashSet<u64> = HashSet::new();
    for (interp, per_amr_hids) in plan.interp_entities.iter().take(2) {
        let unmapped_hns = extract_unmapped_house_numbers(tokens, interp.mask | unit_mask);
        if !unmapped_hns.is_empty() {
            for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[amr_idx];
                if hids.is_empty()
                    || hids.len() > 8
                    || (!attr_has_street_suffix(&amr.row.norm) && hids.len() > 3)
                {
                    continue;
                }
                let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                    *idx < amr.start
                        && is_house_number_adjacent_masked(tokens, *idx, amr.start, amr.len, unit_mask)
                        && lh.len() <= 5
                        && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                });
                let mut keys: Vec<u64> = Vec::new();
                for (tok_idx, hn) in &unmapped_hns {
                    if !is_house_number_adjacent_masked(tokens, *tok_idx, amr.start, amr.len, unit_mask) {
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
                        amr.len,
                        clause_break_mask,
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
                            if prefetched_addr.len() < 4 && prefetched_addr.insert(af.block.offset)
                            {
                                cache.get_shard_addr_block(sp, root.compression, af.block, missing)?;
                            }
                        }
                    }
                }
            }
        }
        if interp.focus_area_sr < 5.0e-5 {
            let mut admin_cells: Vec<u64> = Vec::with_capacity(8);
            if let Some((la, lo)) = interp.focus.approx_center() {
                push_unique_cells(&mut admin_cells, cover_point(la, lo, 2_000.0, 4).cells());
            }
            for &c in interp.focus.cells().iter().take(4) {
                if !admin_cells.contains(&c) {
                    admin_cells.push(c);
                }
            }
            for &c in &admin_cells {
                let cid = CellId(c);
                for af in root.find_admin_blocks_for_s2_range(
                    cid.range_min().0,
                    cid.range_max().0,
                    1,
                ) {
                    if prefetched_admin.len() < 3 && prefetched_admin.insert(af.block.offset) {
                        cache.get_shard_admin_block(sp, root.compression, af.block, missing)?;
                    }
                }
            }
            for hids in per_amr_hids {
                if prefetched_admin.len() >= 3 {
                    break;
                }
                for &hid in hids.iter().take(2) {
                    if prefetched_admin.len() >= 3 {
                        break;
                    }
                    if let Some(ef) = root.find_ent_block_by_id(hid) {
                        for af in root.find_admin_blocks_for_s2_range(
                            ef.first_s2_cell,
                            ef.last_s2_cell,
                            1,
                        ) {
                            if prefetched_admin.len() < 3 && prefetched_admin.insert(af.block.offset)
                            {
                                cache.get_shard_admin_block(sp, root.compression, af.block, missing)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Stage 5: Load all needed `ENTS` Hilbert blocks (including Section 5.5 focus expansion + `POI_TOK` / `ST_TOK`)
/// in parallel, AND speculatively prefetch matching `ADDR` + local `ADMIN` blocks (`-1 RTT`).
pub(super) fn stage_load_entities(
    qctx: &SearchQueryCtx<'_>,
    roots: &[(String, Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    shard_attr_hits: &[Vec<MatchedAmr>],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<EntityStage> {
    let clause_break_mask = qctx.clause_break_mask;
    let global_query_zip_mask = qctx.global_query_zip_mask;
    let mut shard_entities: Vec<HashMap<u32, TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_focus_streets: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_focus_pois: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_poi_tok_df: Vec<HashMap<String, usize>> = Vec::with_capacity(roots.len());

    // Pass 1: load planned `ENTS` blocks across every routed shard in parallel so cross-shard
    // major cities and IATA airports are known before launching any spatial `POIS` scan.
    struct Pass1Shard {
        needed_ent_fences: Vec<EntFence>,
        initial_plan_fence_cnt: usize,
        ent_map: HashMap<u32, TxgEntity>,
        loaded_plan_offsets: HashSet<u64>,
        any_plan_ent_missing: bool,
    }
    let mut pass1: Vec<Pass1Shard> = Vec::with_capacity(roots.len());
    let mut any_shard_plan_missing = false;
    for (plan, (sp, root)) in shard_plans.iter().zip(roots.iter()) {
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
        let initial_plan_fence_cnt = needed_ent_fences.len();
        let mut ent_map: HashMap<u32, TxgEntity> = HashMap::new();
        let mut loaded_plan_offsets: HashSet<u64> = HashSet::new();
        let mut any_plan_ent_missing = false;
        for ef in &needed_ent_fences {
            if let Some(ents) = cache.get_shard_ent_block(sp, root.compression, *ef, missing)? {
                loaded_plan_offsets.insert(ef.block.offset);
                for e in ents.iter() {
                    if plan.entity_ids.binary_search(&e.hilbert_id).is_ok() {
                        ent_map.insert(e.hilbert_id, e.clone());
                    }
                }
            } else {
                any_plan_ent_missing = true;
            }
        }
        any_shard_plan_missing |= any_plan_ent_missing;
        pass1.push(Pass1Shard {
            needed_ent_fences,
            initial_plan_fence_cnt,
            ent_map,
            loaded_plan_offsets,
            any_plan_ent_missing,
        });
    }

    // Mirror `search_poi_expand::try_txg_viewport_local_place_match` (`skip_viewport_pois`) so
    // Stage 5 never downloads 140+ spatial `POIS` blocks around a viewport when another shard
    // already holds an exact major city/region/country or canonical IATA hub.
    let skip_viewport_pois = if !any_shard_plan_missing
        && qctx.focus_pt.is_some()
        && qctx.tokens.len() <= 3
    {
        let q_norm = normalize_attribute(qctx.trimmed);
        let q_is_iata = is_iata_query(qctx.tokens);
        let iata_airport_norm = q_is_iata.then(|| format!("{} airport", qctx.tokens[0]));
        shard_plans.iter().enumerate().any(|(si, plan)| {
            let ent_map = &pass1[si].ent_map;
            let amrs = &shard_attr_hits[si];
            plan.interp_entities.iter().any(|(interp, per_amr_hids)| {
                interp.amr_indices.iter().zip(per_amr_hids.iter()).any(|(&ai, hids)| {
                    let amr = &amrs[ai];
                    if !amr.exact || attr_has_street_suffix(&amr.row.norm) {
                        return false;
                    }
                    hids.iter().filter_map(|id| ent_map.get(id)).any(|e| {
                        let pop = e.popularity();
                        let major_macro = is_macro_admin_layer(e.layer)
                            && amr.row.norm == q_norm
                            && normalize_attribute(&e.name) == q_norm
                            && (e.layer == LAYER_COUNTRY
                                || (e.layer == LAYER_REGION && pop >= 0.72)
                                || (e.layer == LAYER_LOCALITY && pop >= 0.78));
                        let major_iata = q_is_iata
                            && e.source == SOURCE_CANONICAL
                            && e.layer == LAYER_CAMPUS
                            && pop >= 0.78
                            && name_mentions_airport(&e.name)
                            && (amr.row.norm == qctx.tokens[0]
                                || iata_airport_norm
                                    .as_deref()
                                    .is_some_and(|an| amr.row.norm == an));
                        major_macro || major_iata
                    })
                })
            })
        })
    } else {
        false
    };

    for (si, ((plan, (sp, root)), p1)) in shard_plans
        .iter()
        .zip(roots.iter())
        .zip(pass1)
        .enumerate()
    {
        let Pass1Shard {
            mut needed_ent_fences,
            initial_plan_fence_cnt,
            mut ent_map,
            loaded_plan_offsets,
            any_plan_ent_missing,
        } = p1;
        let want_focus_expansion =
            !plan.focus_expansion_cells.is_empty() || plan.focus_expansion_center.is_some();
        let exact_anchor_center = if want_focus_expansion && !any_plan_ent_missing {
            resolve_exact_anchor_center(
                plan,
                &shard_attr_hits[si],
                &ent_map,
                clause_break_mask,
                global_query_zip_mask,
            )
        } else {
            None
        };
        let eff_focus_center = match (plan.focus_expansion_center, exact_anchor_center) {
            (Some((cla, clo)), Some((ela, elo)))
                if haversine_meters(cla, clo, ela, elo) > 12_000.0 =>
            {
                Some((ela, elo))
            }
            (Some(c), _) => Some(c),
            (None, e) => e,
        };

        let sctx = ShardStageCtx {
            sp,
            root,
            plan,
            amrs: &shard_attr_hits[si],
        };
        let probe_state = TokProbeState {
            eff_focus_center,
            exact_anchor_center,
            any_plan_ent_missing,
        };
        let viewport_only_skipped = skip_viewport_pois && !plan.focus_expansion_is_address;
        let (poi_tok_hit_hids, poi_tok_df, poi_tok_resolved) = if viewport_only_skipped {
            (HashSet::new(), HashMap::new(), true)
        } else {
            probe_poi_tok_index(
                qctx,
                &sctx,
                probe_state,
                cache,
                missing,
                &mut needed_ent_fences,
            )?
        };
        let st_tok_hit_hids = probe_st_tok_index(
            qctx,
            &sctx,
            probe_state,
            cache,
            missing,
            &mut needed_ent_fences,
        )?;

        let has_dedicated_pois = !plan.focus_expansion_is_address && !root.poi_fences.is_empty();
        let mut focus_fences: Vec<EntFence> = Vec::new();
        let mut focus_poi_fences: Vec<PoiFence> = Vec::new();
        if want_focus_expansion && !viewport_only_skipped {
            if has_dedicated_pois {
                if !poi_tok_resolved && !any_shard_plan_missing {
                    if let Some((cla, clo)) = eff_focus_center {
                        let p_cell = s2_cell_l30(cla, clo);
                        for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 4) {
                            push_unique_fence(&mut focus_poi_fences, pf, 192, |f| f.block.offset);
                        }
                        for rad_m in [2_000.0_f64, 6_000.0] {
                            let cap = cover_point(cla, clo, rad_m, 8);
                            collect_s2_fences_for_cells(
                                &mut focus_poi_fences,
                                cap.cells(),
                                20,
                                192,
                                |lo, hi, lim| root.find_poi_blocks_for_s2_range(lo, hi, lim),
                                |f| f.block.offset,
                            );
                        }
                    }
                    let cap_cells =
                        &plan.focus_expansion_cells[..plan.focus_expansion_cells.len().min(24)];
                    collect_s2_fences_for_cells(
                        &mut focus_poi_fences,
                        cap_cells,
                        20,
                        192,
                        |lo, hi, lim| root.find_poi_blocks_for_s2_range(lo, hi, lim),
                        |f| f.block.offset,
                    );
                }
            } else if !plan.focus_expansion_cells.is_empty() {
                if let Some((cla, clo)) = eff_focus_center {
                    let p_cell = s2_cell_l30(cla, clo);
                    for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 4) {
                        push_unique_fence(&mut focus_fences, ef, 192, |f| f.block.offset);
                    }
                    let cap = cover_point(cla, clo, 2_000.0, 8);
                    collect_s2_fences_for_cells(
                        &mut focus_fences,
                        cap.cells(),
                        24,
                        192,
                        |lo, hi, lim| root.find_ent_blocks_for_s2_range(lo, hi, lim),
                        |f| f.block.offset,
                    );
                }
                let cap_cells =
                    &plan.focus_expansion_cells[..plan.focus_expansion_cells.len().min(24)];
                collect_s2_fences_for_cells(
                    &mut focus_fences,
                    cap_cells,
                    20,
                    192,
                    |lo, hi, lim| root.find_ent_blocks_for_s2_range(lo, hi, lim),
                    |f| f.block.offset,
                );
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

        let mut focus_streets: Vec<TxgEntity> = Vec::new();
        let mut focus_pois: Vec<TxgEntity> = Vec::new();
        let mut seen_street: HashSet<u32> = HashSet::new();
        let mut seen_poi: HashSet<u32> = HashSet::new();
        let has_tok_hits = !st_tok_hit_hids.is_empty() || !poi_tok_hit_hids.is_empty();
        for (ef_idx, ef) in needed_ent_fences.iter().enumerate() {
            let is_focus = focus_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset);
            let is_initial_plan = ef_idx < initial_plan_fence_cnt;
            let already_loaded_plan = is_initial_plan && loaded_plan_offsets.contains(&ef.block.offset);
            // Skip blocks already fetched (or already queued in `missing`) when no focus/token scan needs them.
            if is_initial_plan && ((!already_loaded_plan) || (!is_focus && !has_tok_hits)) {
                continue;
            }
            if let Some(ents) = cache.get_shard_ent_block(sp, root.compression, *ef, missing)? {
                for e in ents.iter() {
                    if ((is_focus && plan.focus_expansion_is_address)
                        || st_tok_hit_hids.contains(&e.hilbert_id))
                        && e.layer == LAYER_STREET
                        && seen_street.insert(e.hilbert_id)
                    {
                        focus_streets.push(e.clone());
                    } else if (is_focus || poi_tok_hit_hids.contains(&e.hilbert_id))
                        && is_poi_layer(e.layer)
                        && seen_poi.insert(e.hilbert_id)
                    {
                        focus_pois.push(e.clone());
                    }
                    if !already_loaded_plan && plan.entity_ids.binary_search(&e.hilbert_id).is_ok() {
                        ent_map.entry(e.hilbert_id).or_insert_with(|| e.clone());
                    }
                }
            }
        }
        for pf in &focus_poi_fences {
            if let Some(pois) = cache.get_shard_poi_block(sp, root.compression, *pf, missing)? {
                for e in pois.iter() {
                    if seen_poi.insert(e.hilbert_id) {
                        focus_pois.push(e.clone());
                    }
                }
            }
        }

        if !missing.is_empty() && !root.addr_fences.is_empty() {
            prefetch_stage6_blocks(qctx, &sctx, cache, missing)?;
        }

        shard_entities.push(ent_map);
        shard_focus_streets.push(focus_streets);
        shard_focus_pois.push(focus_pois);
        shard_poi_tok_df.push(poi_tok_df);
    }
    Ok(EntityStage {
        shard_entities,
        shard_focus_streets,
        shard_focus_pois,
        shard_poi_tok_df,
    })
}

fn collect_postcode_snap_streets(
    si: usize,
    hids: &[u32],
    ent_map: &HashMap<u32, TxgEntity>,
    anchor: Option<(f64, f64)>,
    out: &mut BTreeSet<(usize, u32)>,
) {
    let mut segs: Vec<&TxgEntity> = hids
        .iter()
        .filter_map(|hid| ent_map.get(hid))
        .filter(|e| e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0))
        .collect();
    if segs.is_empty() {
        return;
    }
    if let Some((ala, alo)) = anchor {
        segs.sort_by(|a, b| {
            haversine_meters(a.lat, a.lon, ala, alo)
                .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
        });
    }
    for st in segs.into_iter().take(6) {
        out.insert((si, st.hilbert_id));
    }
}

fn load_addr_fences(
    si: usize,
    sp: &str,
    root: &ShardRoot,
    fences: Vec<AddrFence>,
    state: &mut AddrLoadState,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    for af in fences {
        if !state.seen_blocks.insert((si, af.block.offset)) {
            continue;
        }
        if let Some(rows) = cache.get_shard_addr_block(sp, root.compression, af.block, missing)? {
            for a in rows.iter() {
                state
                    .addr_by_street
                    .entry((si, a.street_hilbert_id))
                    .or_default()
                    .push(a.clone());
            }
        }
    }
    Ok(())
}

/// Stage 6b: Pure-serverless `RGEO` coincident-alias rooftop & interpolation fallback.
fn probe_rgeo_coincident_aliases(
    roots: &[(String, Arc<ShardRoot>)],
    shard_entities: &[HashMap<u32, TxgEntity>],
    rgeo_alias_probes: &[(usize, u32, Vec<u64>, bool, bool)],
    had_addr_missing: bool,
    addr_by_street: &mut HashMap<(usize, u32), Vec<TxgAddr>>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let mut rgeo_tiles_per_shard: Vec<usize> = vec![0; roots.len()];
    let core_stem = |s: &str| -> String {
        s.split_whitespace()
            .filter(|t| !is_bare_street_affix(t) && !is_directional(t))
            .collect::<Vec<_>>()
            .join(" ")
    };

    for (si, st_hid, adj_keys, has_addrs, is_unanchored) in rgeo_alias_probes {
        let si = *si;
        let st_hid = *st_hid;
        if had_addr_missing && *has_addrs {
            continue;
        }
        if *is_unanchored
            && addr_by_street.values().any(|addrs| {
                addrs
                    .iter()
                    .any(|a| !a.is_range_anchor && adj_keys.contains(&a.hn_key))
            })
        {
            continue;
        }
        let (sp, root) = &roots[si];
        if root.rgeo_fences.is_empty() || rgeo_tiles_per_shard[si] >= 10 {
            continue;
        }
        if let Some(existing) = addr_by_street.get(&(si, st_hid)) {
            if existing.iter().any(|a| adj_keys.contains(&a.hn_key)) {
                continue;
            }
            if existing.len() >= 3 {
                let target_nums: Vec<i64> = adj_keys
                    .iter()
                    .map(|&k| (k >> 32) as i64)
                    .filter(|&n| n > 0 && n <= 99_999)
                    .collect();
                let has_near_num = target_nums.is_empty()
                    || existing.iter().any(|a| {
                        let an = (a.hn_key >> 32) as i64;
                        an > 0 && target_nums.iter().any(|&tn| (an - tn).abs() <= 200)
                    });
                if has_near_num {
                    continue;
                }
            }
        }
        let Some(st) = shard_entities[si].get(&st_hid) else {
            continue;
        };
        let mut sample_pts: Vec<(f64, f64)> = Vec::with_capacity(5);
        if !st.polyline.is_empty() {
            let n = st.polyline.len();
            sample_pts.push(st.polyline[0]);
            if n >= 5 {
                sample_pts.push(st.polyline[n / 4]);
            }
            if n >= 3 {
                sample_pts.push(st.polyline[n / 2]);
            }
            if n >= 5 {
                sample_pts.push(st.polyline[(3 * n) / 4]);
            }
            if n >= 2 {
                sample_pts.push(st.polyline[n - 1]);
            }
        } else {
            sample_pts.push((st.lat, st.lon));
        }
        let mut rgeo_fences: Vec<crate::v4::RgeoFence> = Vec::new();
        for (la, lo) in sample_pts {
            for &c in cover_point(la, lo, 400.0, 4).cells() {
                let cid = CellId(c);
                for rf in root.find_rgeo_tiles_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                {
                    if rgeo_fences.len() < 6
                        && rgeo_tiles_per_shard[si] < 12
                        && !rgeo_fences.iter().any(|x| x.block.offset == rf.block.offset)
                    {
                        rgeo_fences.push(rf);
                        rgeo_tiles_per_shard[si] += 1;
                    }
                }
            }
        }
        if rgeo_fences.is_empty() {
            continue;
        }
        let st_norm = normalize_attribute(&st.name);
        let st_nums: Vec<&str> = st_norm
            .split_whitespace()
            .filter(|w| w.bytes().all(|b| b.is_ascii_digit()))
            .collect();
        let st_dir = extract_street_directional(&st_norm);
        let st_core = core_stem(&st_norm);
        let mut existing_keys: HashSet<(u64, i32, i32)> = addr_by_street
            .get(&(si, st_hid))
            .map(|v| {
                v.iter()
                    .map(|a| {
                        (
                            a.hn_key,
                            (a.lat * 1e5).round() as i32,
                            (a.lon * 1e5).round() as i32,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();

        for rf in rgeo_fences {
            let Some(tile) = cache.get_shard_rgeo_tile(sp, root.compression, rf.block, missing)?
            else {
                continue;
            };
            let mut by_sidx: HashMap<u16, Vec<usize>> = HashMap::new();
            for (ai, a) in tile.addrs.iter().enumerate() {
                if tile
                    .streets
                    .get(a.street_idx as usize)
                    .is_some_and(|rs| rs.hilbert_id != st_hid)
                {
                    by_sidx.entry(a.street_idx).or_default().push(ai);
                }
            }
            for (sidx, idxs) in by_sidx {
                let rs = &tile.streets[sidx as usize];
                let rs_norm = normalize_attribute(&rs.name);
                let same_hwy_num = !st_nums.is_empty()
                    && rs_norm.split_whitespace().any(|w| st_nums.contains(&w))
                    && (["route", "rt", "hwy", "highway", "us ", "sr ", "fm ", "cr "]
                        .iter()
                        .any(|k| st_norm.contains(k))
                        || rs_norm.contains("highway")
                        || rs_norm.contains("route"));
                let rs_dir = extract_street_directional(&rs_norm);
                let dirs_compatible = match (st_dir, rs_dir) {
                    (Some(a), Some(b)) => !are_opposite_directionals(a, b),
                    _ => true,
                };
                let same_core = dirs_compatible
                    && st_core.chars().count() >= 5
                    && st_core == core_stem(&rs_norm);
                let is_name_alias = rs_norm == st_norm || same_hwy_num || same_core;
                let max_d = if is_name_alias {
                    if st.polyline.is_empty() { 120.0 } else { 60.0 }
                } else {
                    30.0
                };
                let near_pts: Vec<(usize, f64)> = idxs
                    .into_iter()
                    .filter_map(|ai| {
                        let a = &tile.addrs[ai];
                        let (_, _, d) = entity_closest_point_and_dist_m(a.lat, a.lon, st);
                        (d <= max_d).then_some((ai, d))
                    })
                    .collect();
                if near_pts.is_empty() {
                    continue;
                }
                let qualified = is_name_alias
                    || (!st.polyline.is_empty()
                        && near_pts.len() >= 2
                        && {
                            let a0 = &tile.addrs[near_pts[0].0];
                            near_pts.iter().skip(1).any(|&(ai, _)| {
                                let a = &tile.addrs[ai];
                                haversine_meters(a0.lat, a0.lon, a.lat, a.lon) >= 60.0
                            })
                        });
                if !qualified {
                    continue;
                }
                let entry = addr_by_street.entry((si, st_hid)).or_default();
                for (ai, _) in near_pts {
                    let a = &tile.addrs[ai];
                    let k = hn_sort_key(&a.housenumber);
                    let dedup_k = (k, (a.lat * 1e5).round() as i32, (a.lon * 1e5).round() as i32);
                    if existing_keys.insert(dedup_k) {
                        entry.push(TxgAddr {
                            street_hilbert_id: st_hid,
                            hn_key: k,
                            housenumber: a.housenumber.clone(),
                            lat: a.lat,
                            lon: a.lon,
                            postcode: a.postcode.clone(),
                            is_parcel: a.is_parcel,
                            is_range_anchor: false,
                            apn: a.apn.clone(),
                            locality_override: a.locality_override,
                            to_hn: 0,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

/// Stage 6: Plan and load all `(street_hid, hn_key)` `ADDR` blocks + local `ADMIN` blocks in 1 RTT.
pub(super) fn stage_load_addrs_and_locals(
    qctx: &SearchQueryCtx<'_>,
    roots: &[(String, Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    attr_stage: &AttrMacroStage,
    ent_stage: &EntityStage,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<AddrAndLocalStage> {
    let SearchQueryCtx {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
        is_intersection_query,
        focus_pt,
        ..
    } = *qctx;
    let shard_entities = ent_stage.shard_entities.as_slice();
    let shard_attr_hits = attr_stage.shard_attr_hits.as_slice();
    let shard_focus_streets = ent_stage.shard_focus_streets.as_slice();
    let mut addr_lookups: Vec<(usize, u32, u64)> = Vec::new();
    let mut seen_addr_lookup: HashSet<(usize, u32, u64)> = HashSet::new();
    let mut push_addr_lookup = |si: usize, hid: u32, k: u64| {
        if seen_addr_lookup.insert((si, hid, k)) {
            addr_lookups.push((si, hid, k));
        }
    };
    let mut rgeo_alias_probes: Vec<(usize, u32, Vec<u64>, bool, bool)> = Vec::new();
    let mut seen_rgeo_probe: HashSet<(usize, u32)> = HashSet::new();
    let mut intersection_streets: BTreeSet<(usize, u32)> = BTreeSet::new();
    let mut postcode_snap_streets: BTreeSet<(usize, u32)> = BTreeSet::new();
    let mut rescued_streets_by_shard: Vec<Vec<RescuedStreet>> = vec![Vec::new(); roots.len()];

    for (si, plan) in shard_plans.iter().enumerate() {
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let mut shard_street_budget = 0usize;
        let mut seen_street_in_shard: HashSet<u32> = HashSet::new();

        for (interp_idx, (interp, per_amr_hids)) in plan.interp_entities.iter().enumerate() {
            let unmapped_hns = extract_unmapped_house_numbers(tokens, interp.mask | unit_mask);
            if unmapped_hns.is_empty() {
                if is_intersection_query {
                    let (anchor, _, _) =
                        compute_interp_anchor(interp, per_amr_hids, amrs, ent_map, false);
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
                            per_amr_streets.push(segs);
                        }
                    }
                    if per_amr_streets.len() >= 2 {
                        for i in 0..per_amr_streets.len() {
                            let mut ranked: Vec<(f64, u32)> = per_amr_streets[i]
                                .iter()
                                .map(|sa| {
                                    let min_d = per_amr_streets
                                        .iter()
                                        .enumerate()
                                        .filter(|&(j, _)| j != i)
                                        .flat_map(|(_, other)| other.iter())
                                        .map(|sb| haversine_meters(sa.lat, sa.lon, sb.lat, sb.lon))
                                        .fold(f64::INFINITY, f64::min);
                                    (min_d, sa.hilbert_id)
                                })
                                .collect();
                            ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                            for (_, hid) in ranked.into_iter().take(6) {
                                intersection_streets.insert((si, hid));
                            }
                        }
                    }
                } else if global_query_zip_mask != 0 && interp_idx < 4 {
                    let (anchor, _, _) =
                        compute_interp_anchor(interp, per_amr_hids, amrs, ent_map, false);
                    for hids in per_amr_hids {
                        collect_postcode_snap_streets(
                            si,
                            hids,
                            ent_map,
                            anchor,
                            &mut postcode_snap_streets,
                        );
                    }
                }
                continue;
            }
            let (anchor, _, anchor_rank) =
                compute_interp_anchor(interp, per_amr_hids, amrs, ent_map, true);
            let is_bare_unanchored = anchor_rank == 0 && interp.amr_indices.len() <= 1;
            let eff_anchor = (!is_bare_unanchored)
                .then_some(anchor)
                .flatten()
                .or(focus_pt);
            for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[amr_idx];
                let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                    *idx < amr.start
                        && is_house_number_adjacent_masked(tokens, *idx, amr.start, amr.len, unit_mask)
                        && lh.len() <= 5
                        && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                });
                let mut adj_hn_keys: Vec<u64> = Vec::new();
                for (tok_idx, hn) in &unmapped_hns {
                    if !is_house_number_adjacent_masked(tokens, *tok_idx, amr.start, amr.len, unit_mask) {
                        continue;
                    }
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
                        amr.len,
                        clause_break_mask,
                        interp.mask | unit_mask,
                    ) {
                        let k = hn_sort_key(&cand);
                        if !adj_hn_keys.contains(&k) {
                            adj_hn_keys.push(k);
                        }
                    }
                }
                if adj_hn_keys.is_empty() {
                    if global_query_zip_mask != 0 && interp_idx < 4 {
                        collect_postcode_snap_streets(
                            si,
                            hids,
                            ent_map,
                            eff_anchor,
                            &mut postcode_snap_streets,
                        );
                    }
                    continue;
                }
                let mut all_street_segs: Vec<&TxgEntity> = hids
                    .iter()
                    .filter_map(|hid| ent_map.get(hid))
                    .filter(|e| e.layer == LAYER_STREET)
                    .collect();
                if let Some((ala, alo)) = eff_anchor {
                    all_street_segs.sort_by(|a, b| {
                        haversine_meters(a.lat, a.lon, ala, alo)
                            .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                            .then_with(|| a.hilbert_id.cmp(&b.hilbert_id))
                    });
                }
                for st in all_street_segs.iter().take(6) {
                    if seen_rgeo_probe.insert((si, st.hilbert_id)) {
                        rgeo_alias_probes.push((
                            si,
                            st.hilbert_id,
                            adj_hn_keys.clone(),
                            (st.flags & ENT_FLAG_HAS_ADDRS) != 0,
                            is_bare_unanchored,
                        ));
                    }
                }
                let seg_cap = if interp_idx == 0 && is_bare_unanchored && focus_pt.is_none() {
                    48
                } else if interp_idx < 2 {
                    24
                } else {
                    16
                };
                for (seg_idx, st) in all_street_segs
                    .into_iter()
                    .filter(|e| (e.flags & ENT_FLAG_HAS_ADDRS) != 0)
                    .take(seg_cap)
                    .enumerate()
                {
                    if shard_street_budget >= 80 && !seen_street_in_shard.contains(&st.hilbert_id) {
                        break;
                    }
                    if seen_street_in_shard.insert(st.hilbert_id) {
                        shard_street_budget += 1;
                    }
                    let key_cap = if seg_idx < 12 { 3 } else { 2 };
                    for &k in adj_hn_keys.iter().take(key_cap) {
                        push_addr_lookup(si, st.hilbert_id, k);
                    }
                }
            }
        }

        if !shard_focus_streets[si].is_empty() {
            let rescued = find_rescued_streets(
                &RescueQuery {
                    tokens,
                    unit_mask,
                    clause_break_mask,
                    global_query_zip_mask,
                },
                plan,
                amrs,
                ent_map,
                &shard_focus_streets[si],
            );
            for rs in &rescued {
                if rs.hn.is_empty() {
                    if global_query_zip_mask != 0 {
                        for st in rs.segs.iter().take(6) {
                            if st.flags & ENT_FLAG_HAS_ADDRS != 0 {
                                postcode_snap_streets.insert((si, st.hilbert_id));
                            }
                        }
                    }
                    continue;
                }
                let mut rs_cands = vec![rs.hn.clone()];
                push_hn_stem_fallbacks(&rs.hn, &mut rs_cands);
                let mut rs_keys: Vec<u64> = Vec::with_capacity(rs_cands.len());
                for c in &rs_cands {
                    let k = hn_sort_key(c);
                    if !rs_keys.contains(&k) {
                        rs_keys.push(k);
                    }
                }
                for st in rs.segs.iter().take(8) {
                    if st.flags & ENT_FLAG_HAS_ADDRS != 0 {
                        for &k in rs_keys.iter().take(2) {
                            push_addr_lookup(si, st.hilbert_id, k);
                        }
                    }
                }
            }
            rescued_streets_by_shard[si] = rescued;
        }
    }

    let mut addr_state = AddrLoadState {
        seen_blocks: HashSet::new(),
        addr_by_street: HashMap::new(),
    };
    let dense_addr_fanout = addr_lookups.len() > 20;
    for (lookup_idx, &(si, street_hid, hn_key)) in addr_lookups.iter().enumerate() {
        let (sp, root) = &roots[si];
        let max_addr_blks = if dense_addr_fanout && lookup_idx >= 16 { 3 } else { 4 };
        let fences = root.find_addr_blocks(street_hid, Some(hn_key), max_addr_blks);
        load_addr_fences(si, sp, root, fences, &mut addr_state, cache, missing)?;
    }
    for &(si, street_hid) in intersection_streets.iter().chain(postcode_snap_streets.iter()) {
        let (sp, root) = &roots[si];
        let fences = root.find_addr_blocks(street_hid, None, 10);
        load_addr_fences(si, sp, root, fences, &mut addr_state, cache, missing)?;
    }
    let mut addr_by_street = addr_state.addr_by_street;

    probe_rgeo_coincident_aliases(
        roots,
        shard_entities,
        &rgeo_alias_probes,
        !missing.is_empty(),
        &mut addr_by_street,
        cache,
        missing,
    )?;

    // Collect local ADMIN blocks deterministically around the top interpretation entities.
    let mut admin_locals_by_shard: Vec<Vec<TxgAdmin>> = vec![Vec::new(); roots.len()];
    for (si, (sp, root)) in roots.iter().enumerate() {
        let mut probe_points: Vec<(f64, f64)> = Vec::new();
        if let Some((fla, flo)) = focus_pt {
            if fla >= root.min_lat - 0.1
                && fla <= root.max_lat + 0.1
                && flo >= root.min_lon - 0.1
                && flo <= root.max_lon + 0.1
            {
                probe_points.push((fla, flo));
            }
        }
        'probe: for (_, per_amr_hids) in &shard_plans[si].interp_entities {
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
                            break 'probe;
                        }
                    }
                }
            }
        }
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        for (la, lo) in probe_points {
            let cap = cover_point(la, lo, 2_000.0, 4);
            collect_s2_fences_for_cells(
                &mut admin_fences,
                cap.cells(),
                1,
                3,
                |lo, hi, lim| root.find_admin_blocks_for_s2_range(lo, hi, lim),
                |f| f.block.offset,
            );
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

pub(super) fn expand_unit_mask(tokens: &[String], mut unit_mask: u64) -> u64 {
    for i in 0..tokens.len().min(63) {
        if (unit_mask & (1u64 << i)) == 0
            && is_unit_designator(&tokens[i])
            && tokens.get(i + 1).is_some_and(|n| {
                if tokens[i] == "fl" && n.len() >= 4 && n.bytes().all(|b| b.is_ascii_digit()) {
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
                    && (4..=8).contains(&amr.row.norm.len())
                    && amr.row.norm.bytes().all(|b| b.is_ascii_digit())
                    && !should_skip_attr_span(tokens, amr.start, amr.len, &amr.row.norm);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_tok_matched_hids_deduplicates_votes_for_same_token_across_blocks() {
        let cell = s2_cell_l30(37.7749, -122.4194);
        let root = ShardRoot {
            version: crate::TXG_VERSION,
            compression: crate::codec::Compression::None,
            shard_id: "test".into(),
            min_lat: 37.0,
            min_lon: -123.0,
            max_lat: 38.0,
            max_lon: -122.0,
            admin_names_block: BlockRef::default(),
            macro_poly_fences: Vec::new(),
            attr_fences: Vec::new(),
            ent_fences: vec![
                EntFence {
                    first_hilbert_id: 1,
                    first_s2_cell: cell,
                    last_s2_cell: cell,
                    block: BlockRef { offset: 100, comp_len: 10, raw_len: 10 },
                },
                EntFence {
                    first_hilbert_id: 2,
                    first_s2_cell: cell,
                    last_s2_cell: cell,
                    block: BlockRef { offset: 200, comp_len: 10, raw_len: 10 },
                },
            ],
            addr_fences: Vec::new(),
            admin_fences: Vec::new(),
            rgeo_fences: Vec::new(),
            poi_fences: Vec::new(),
            poi_tok_fences: Vec::new(),
            st_tok_fences: Vec::new(),
        };
        // Entity 1 matches fuzzy "mision" in TWO separate blocks for the SAME query token "mision"
        // (simulating primary + neighbor block); Entity 2 matches TWO distinct tokens ("mision" + "market").
        // With `max_hids = 1`, Entity 2 MUST win — duplicate blocks for "mision" must NOT double-vote Entity 1.
        let b1 = Arc::new(vec![PoiTokRow {
            token: "mission".into(),
            hids: vec![1, 2],
        }]);
        let b2 = Arc::new(vec![PoiTokRow {
            token: "missions".into(),
            hids: vec![1],
        }]);
        let b3 = Arc::new(vec![PoiTokRow {
            token: "market".into(),
            hids: vec![2],
        }]);
        let loaded = vec![
            ("mision".to_string(), b1),
            ("mision".to_string(), b2),
            ("market".to_string(), b3),
        ];
        let mut needed = Vec::new();
        let hits = select_tok_matched_hids(
            &root,
            &loaded,
            &[cell],
            TokSelectCfg {
                eff_focus_center: None,
                fuzzy_is_street: true,
                max_hids: 1,
                max_blocks: 2,
            },
            None,
            &mut needed,
        );
        assert!(hits.contains(&2), "2-token match must outrank single-token multi-block fuzzy hit");
        assert!(!hits.contains(&1), "duplicate blocks for same query token must not double-vote");
    }

    #[test]
    fn plan_focus_expansion_ignores_unmatched_spaced_postcode_inward_code() {
        let fp = texspace_spatial::cover_point(51.5034, -0.1276, 1_500.0, 4);
        let root = ShardRoot {
            version: crate::TXG_VERSION,
            compression: crate::codec::Compression::None,
            shard_id: "gb_lon".into(),
            min_lat: 51.0,
            min_lon: -0.6,
            max_lat: 52.0,
            max_lon: 0.4,
            admin_names_block: BlockRef::default(),
            macro_poly_fences: Vec::new(),
            attr_fences: Vec::new(),
            ent_fences: Vec::new(),
            addr_fences: Vec::new(),
            admin_fences: Vec::new(),
            rgeo_fences: Vec::new(),
            poi_fences: Vec::new(),
            poi_tok_fences: Vec::new(),
            st_tok_fences: Vec::new(),
        };
        let amrs = vec![
            MatchedAmr {
                start: 1,
                len: 2,
                mask: (1u64 << 1) | (1u64 << 2),
                text_score: 1.0,
                exact: true,
                row: AttrRow {
                    norm: "downing st".into(),
                    idf_q8: 180,
                    entity_count: 2,
                    footprint: fp.clone(),
                    postings: AttrPostings::Inline(vec![(s2_cell_l30(51.5034, -0.1276), 1)]),
                },
            },
            MatchedAmr {
                start: 3,
                len: 1,
                mask: 1u64 << 3,
                text_score: 1.0,
                exact: true,
                row: AttrRow {
                    norm: "london".into(),
                    idf_q8: 120,
                    entity_count: 100,
                    footprint: fp.clone(),
                    postings: AttrPostings::Inline(vec![(s2_cell_l30(51.5034, -0.1276), 2)]),
                },
            },
            MatchedAmr {
                start: 4,
                len: 1,
                mask: 1u64 << 4,
                text_score: 1.0,
                exact: true,
                row: AttrRow {
                    norm: "sw1a".into(),
                    idf_q8: 160,
                    entity_count: 20,
                    footprint: fp.clone(),
                    postings: AttrPostings::Inline(vec![(s2_cell_l30(51.5034, -0.1276), 3)]),
                },
            },
        ];
        let interp = Interp {
            mask: (1u64 << 1) | (1u64 << 2) | (1u64 << 3) | (1u64 << 4),
            amr_indices: vec![0, 1, 2],
            focus: fp.clone(),
            focus_area_sr: fp.area_steradians(),
            idf_sum: 3.0,
        };
        let tokens: Vec<String> = ["10", "downing", "street", "london", "sw1a", "2aa"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let query_postcodes = extract_query_postcodes(&tokens, 0);
        let qctx = SearchQueryCtx {
            query: "10 Downing Street, London, SW1A 2AA",
            trimmed: "10 Downing Street, London, SW1A 2AA",
            tokens: &tokens,
            unit_display: None,
            unit_mask: 0,
            clause_break_mask: (1u64 << 2) | (1u64 << 3),
            query_postcodes: &query_postcodes,
            global_query_zip_mask: 1u64 << 4,
            is_intersection_query: false,
            focus_pt: None,
            limit: 5,
        };
        let (cells, center, is_addr) = plan_focus_expansion(
            &qctx,
            &root,
            &[(interp, vec![vec![1], vec![2], vec![3]])],
            &amrs,
            &[],
        );
        assert!(cells.is_empty(), "unmatched UK inward code '2aa' must not trigger 5.5km ENTS scan");
        assert!(center.is_none());
        assert!(!is_addr);
    }
}
