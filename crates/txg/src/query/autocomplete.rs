//! Sans-I/O typeahead autocomplete (`step_autocomplete`) with highlight ranges.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{
    Footprint, S2Footprint, cover_point, haversine_meters, parse_direct_location,
};
use texspace_text::{
    attr_has_street_suffix, compute_highlights, expand_autocomplete_prefix_variants,
    is_bare_street_affix, name_mentions_airport, normalize_attribute, normalize_housenumber,
    romanize_to_latin_variants, split_comma_admin_prefix, strip_directional_affix,
    strip_romance_street_connectors, tokenize,
};

use super::admin::*;
use super::cache::TxgCache;
use super::helpers::{SOURCE_CANONICAL, collect_s2_fences_for_cells, push_unique_fence};
use super::house::{
    HouseHit, block_overlaps_ranges, cell_overlaps_ranges, cluster_street_segments,
    footprint_to_ranges, resolve_house_pooled, snap_street_to_focus,
};
use super::rank::{focus_proximity_bias, unpack_house_hit};
use super::router::pick_shard_for_point;
use super::types::*;
use crate::codec::{NO_ADMIN, hn_sort_key, s2_cell_l30};
use crate::format::*;
use crate::overlay::collect_overlay_search_hits;
use crate::v4::{PoiFence, RgeoFence, ShardSet};

struct ShardStage1 {
    shard_path: String,
    root: Arc<ShardRoot>,
    matching_attrs: Vec<AttrRow>,
    used_fallback: bool,
    macros: Arc<Vec<TxgAdmin>>,
    viewport_ents: Vec<TxgEntity>,
    rgeo_hn_hits: Vec<TxgHit>,
}

struct ShardStage2 {
    shard_path: String,
    root: Arc<ShardRoot>,
    macros: Arc<Vec<TxgAdmin>>,
    ents: Vec<TxgEntity>,
}

type ShardStage3 = (ShardStage2, HashMap<u32, Vec<TxgAddr>>, Vec<TxgAdmin>);

struct AutocompleteCtx<'a> {
    trimmed: &'a str,
    leading_hn: Option<&'a str>,
    street_prefix: &'a str,
    pref_nodir: Option<&'a str>,
    prefix_variants: &'a [String],
    ctx_prefix: Option<&'a str>,
    focus_pt: Option<(f64, f64)>,
    focus_fp: Option<S2Footprint>,
}

pub fn step_autocomplete(
    target: &TxgTarget,
    cache: &mut TxgCache,
    prefix: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let trimmed = prefix.trim();
    if let Some(loc) = parse_direct_location(trimmed) {
        let hit = TxgHit::from_direct_location(loc, trimmed);
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 1,
            results: vec![hit],
            range_stats: cache.take_query_stats(),
        }));
    }
    let raw_tokens = tokenize(trimmed);
    if raw_tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    let (tokens, effective_trimmed) = strip_leading_typeahead_qualifiers(trimmed, &raw_tokens);
    let trimmed = effective_trimmed.as_str();
    let leading_hn = tokens
        .first()
        .filter(|t| t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty() && t.len() <= 6)
        .map(|t| normalize_housenumber(t));
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let comma_admin = if leading_hn.is_none() {
        split_comma_admin_prefix(trimmed)
    } else {
        None
    };

    let mut missing: Vec<RangeReq> = Vec::new();
    let overlay_hits = collect_overlay_search_hits(cache, trimmed, opts, true, &mut missing)?;

    // Case 1: Global place prefix in routed mode (no leading house number -> 1 RTT via router admin blocks).
    let mut router_admin_results: Vec<TxgHit> = Vec::new();
    if leading_hn.is_none() {
        if let TxgTarget::Routed { router_path } = target {
            let (hits, early_return) = collect_router_admin_autocomplete(
                router_path,
                cache,
                trimmed,
                comma_admin.as_ref(),
                focus_pt,
                limit,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            if early_return {
                return Ok(Step::Done(finish_autocomplete_response(
                    prefix,
                    hits,
                    overlay_hits,
                    limit,
                    true,
                    cache,
                )));
            }
            router_admin_results = hits;
        }
    }

    // Case 2: Street/address/POI prefix inside focused or top-prominence routed shard(s).
    let (street_prefix, ctx_prefix) = if leading_hn.is_some() {
        if tokens.len() >= 2 {
            split_street_and_ctx(&tokens[1..])
        } else {
            (String::new(), None)
        }
    } else if let Some((ref p, ref a)) = comma_admin {
        (p.clone(), Some(a.clone()))
    } else {
        (normalize_attribute(trimmed), None)
    };
    let allow_viewport_hn_scan = leading_hn.is_some() && focus_pt.is_some();
    if street_prefix.len() < 2 && !allow_viewport_hn_scan {
        return Ok(Step::Done(finish_autocomplete_response(
            prefix,
            router_admin_results,
            overlay_hits,
            limit,
            false,
            cache,
        )));
    }

    let mut prefix_variants = if street_prefix.len() >= 2 {
        expand_autocomplete_prefix_variants(&street_prefix)
    } else if !street_prefix.is_empty() {
        vec![street_prefix.clone()]
    } else {
        Vec::new()
    };
    if leading_hn.is_none()
        && comma_admin.is_none()
        && (matches!(target, TxgTarget::SingleShard { .. }) || router_admin_results.is_empty())
    {
        for &exp in texspace_text::expand_metro_and_territory_code(&street_prefix) {
            if !prefix_variants.iter().any(|v| v == exp) {
                prefix_variants.push(exp.to_string());
            }
        }
    }

    let pref_nodir = strip_directional_affix(&street_prefix);
    let mut ac = AutocompleteCtx {
        trimmed,
        leading_hn: leading_hn.as_deref(),
        street_prefix: &street_prefix,
        pref_nodir: pref_nodir.as_deref(),
        prefix_variants: &prefix_variants,
        ctx_prefix: ctx_prefix.as_deref(),
        focus_pt,
        focus_fp: None,
    };

    let target_shards = route_autocomplete_shards(
        target,
        &mut ac,
        &router_admin_results,
        cache,
        &mut missing,
    )?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }
    if target_shards.is_empty() {
        return Ok(Step::Done(finish_autocomplete_response(
            prefix,
            router_admin_results,
            overlay_hits,
            limit,
            true,
            cache,
        )));
    }

    // Stage 2A: Load shard roots for all target shards in one batch.
    let mut loaded_roots: Vec<(String, Arc<ShardRoot>)> = Vec::with_capacity(target_shards.len());
    for (sp, hint) in &target_shards {
        if !cache.is_shard_available(sp) {
            continue;
        }
        if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
            loaded_roots.push((sp.clone(), root));
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    ac.focus_fp = ac.focus_pt.map(|(la, lo)| cover_point(la, lo, 30_000.0, 12));

    // Stage 2B: Fetch ATTR prefix blocks + ADMIN_MACRO + viewport-local ENTS / RGEO across shards.
    let mut stage1 = Vec::with_capacity(loaded_roots.len());
    for (shard_path, root) in loaded_roots {
        let s1 = load_autocomplete_shard_stage1(shard_path, root, &ac, cache, &mut missing)?;
        stage1.push(s1);
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2B-fallback: When viewport-focused autocomplete yields zero local hits in the
    // focused shard for a specific 3+ char prefix (e.g. typing a town/street outside the
    // current map viewport), fall back to global `router.txg` `ATTR` routing so out-of-viewport
    // places still surface in suggestions.
    let local_focused_empty = matches!(target, TxgTarget::Routed { .. })
        && ac.focus_pt.is_some()
        && router_admin_results.len() < limit
        && street_prefix.len() >= 3
        && stage1.iter().all(|s1| {
            s1.matching_attrs.is_empty()
                && s1.viewport_ents.is_empty()
                && s1.rgeo_hn_hits.is_empty()
        });
    if local_focused_empty {
        ac.focus_pt = None;
        ac.focus_fp = None;
        let global_shards = route_autocomplete_shards(
            target,
            &mut ac,
            &router_admin_results,
            cache,
            &mut missing,
        )?;
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }
        let mut global_roots: Vec<(String, Arc<ShardRoot>)> =
            Vec::with_capacity(global_shards.len());
        for (sp, hint) in &global_shards {
            if !cache.is_shard_available(sp) {
                continue;
            }
            if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
                global_roots.push((sp.clone(), root));
            }
        }
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }
        stage1.clear();
        for (shard_path, root) in global_roots {
            let s1 = load_autocomplete_shard_stage1(shard_path, root, &ac, cache, &mut missing)?;
            stage1.push(s1);
        }
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }
    }

    // Stage 2C: Collect postings -> ENTS blocks across all target shards.
    let (rgeo_results, stage2) = load_autocomplete_entities(stage1, &ac, cache, &mut missing)?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2D: Fetch ADDR blocks + local ADMIN blocks across all target shards.
    let stage3 = load_autocomplete_addrs_and_locals(
        stage2,
        cache,
        ac.leading_hn,
        &mut missing,
    )?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2E: Score & fuse results across all probed shards + router admin hits + overlays.
    let mut results = router_admin_results;
    results.extend(rgeo_results);
    score_autocomplete_candidates(&stage3, &ac, &mut results);
    let cached_router = cache.any_cached_router();
    let router_shards = cached_router.as_deref().map(|r| r.shards.as_slice());
    for (shard, _, _) in &stage3 {
        backfill_shard_hits(
            &mut results,
            &shard.root.shard_id,
            &shard.macros,
            shard.ents.iter(),
            router_shards,
            cache,
        );
    }

    Ok(Step::Done(finish_autocomplete_response(
        prefix,
        results,
        overlay_hits,
        limit,
        true,
        cache,
    )))
}

fn finish_autocomplete_response(
    prefix: &str,
    mut hits: Vec<TxgHit>,
    overlay_hits: Vec<TxgHit>,
    limit: usize,
    dedupe: bool,
    cache: &mut TxgCache,
) -> TxgSearchResponse {
    hits.extend(overlay_hits);
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    let final_hits = if dedupe {
        dedupe_txg_hits(hits, limit)
    } else {
        hits.truncate(limit);
        hits
    };
    TxgSearchResponse {
        query: prefix.to_string(),
        count: final_hits.len(),
        results: final_hits,
        range_stats: cache.take_query_stats(),
    }
}

/// Strip leading corner/unit qualifiers (`"Cnr George St"`, `"Level 2, 100 King St"`, `"3/45 George St"`).
fn strip_leading_typeahead_qualifiers(trimmed: &str, raw_tokens: &[String]) -> (Vec<String>, String) {
    let mut start = 0usize;
    if raw_tokens.len() >= 2 && matches!(raw_tokens[0].as_str(), "cnr" | "corner") {
        start = if raw_tokens.len() >= 3 && raw_tokens[1] == "of" {
            2
        } else {
            1
        };
    } else if raw_tokens.len() >= 3
        && matches!(
            raw_tokens[0].as_str(),
            "unit" | "suite" | "ste" | "level" | "lvl" | "shop" | "lot" | "apt" | "flat"
        )
        && raw_tokens[1].len() <= 5
        && raw_tokens[1].bytes().any(|b| b.is_ascii_digit())
    {
        start = 2;
    } else if raw_tokens.len() >= 3
        && raw_tokens[0].bytes().all(|b| b.is_ascii_digit())
        && raw_tokens[1].bytes().all(|b| b.is_ascii_digit())
        && trimmed
            .split_whitespace()
            .next()
            .is_some_and(|w| w.contains('/'))
    {
        start = 1;
    }
    let tokens = raw_tokens[start..].to_vec();
    let effective = if tokens.len() < raw_tokens.len() {
        tokens.join(" ")
    } else {
        trimmed.to_string()
    };
    (tokens, effective)
}

/// Collect router admin rows whose `name_norm` starts with `prefix` across 0-RTT `top_admins`,
/// `HOT_PLACES`, and full `ADMIN` blocks, optionally restricting to admin/subadmin layers.
fn collect_router_admin_prefix_rows(
    router_path: &str,
    router: &RouterRoot,
    prefix: &str,
    (hot_cap, full_cap): (usize, usize),
    admin_only: bool,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<RouterAdminRow>> {
    let mut out: Vec<RouterAdminRow> = Vec::new();
    let mut seen_keys: HashSet<(String, u16)> = HashSet::new();
    let mut push_row = |r: &RouterAdminRow| {
        if r.name_norm.starts_with(prefix)
            && (!admin_only || is_admin_or_subadmin_layer(r.layer))
            && seen_keys.insert((r.name_norm.clone(), r.shard_idx))
        {
            out.push(r.clone());
        }
    };
    let start = router
        .top_admins
        .partition_point(|r| r.name_norm.as_str() < prefix);
    for r in &router.top_admins[start..] {
        if !r.name_norm.starts_with(prefix) {
            break;
        }
        push_row(r);
    }
    let mut seen_blk_offs: HashSet<u64> = HashSet::new();
    for f in router
        .find_hot_place_prefix_blocks(prefix, hot_cap)
        .into_iter()
        .chain(router.find_admin_prefix_blocks(prefix, full_cap))
    {
        if !seen_blk_offs.insert(f.block.offset) {
            continue;
        }
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, f.block, missing)?
        {
            for r in rows.iter() {
                push_row(r);
            }
        }
    }
    for &exp in texspace_text::expand_metro_and_territory_code(prefix) {
        let mut found_macro = false;
        for r in router.find_boot_admins(exp) {
            if r.name_norm == exp && is_macro_admin_layer(r.layer) {
                found_macro = true;
                if (!admin_only || is_admin_or_subadmin_layer(r.layer))
                    && seen_keys.insert((r.name_norm.clone(), r.shard_idx))
                {
                    out.push(r.clone());
                }
            }
        }
        if !found_macro {
            for f in router
                .find_hot_place_prefix_blocks(exp, 2)
                .into_iter()
                .chain(router.find_admin_prefix_blocks(exp, 1))
            {
                if !seen_blk_offs.insert(f.block.offset) {
                    continue;
                }
                if let Some(rows) = cache.get_router_admin_block(
                    router_path,
                    router.compression,
                    f.block,
                    missing,
                )? {
                    for r in rows.iter() {
                        if r.name_norm == exp
                            && is_macro_admin_layer(r.layer)
                            && (!admin_only || is_admin_or_subadmin_layer(r.layer))
                            && seen_keys.insert((r.name_norm.clone(), r.shard_idx))
                        {
                            out.push(r.clone());
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn collect_router_admin_autocomplete(
    router_path: &str,
    cache: &mut TxgCache,
    trimmed: &str,
    comma_admin: Option<&(String, String)>,
    focus_pt: Option<(f64, f64)>,
    limit: usize,
    missing: &mut Vec<RangeReq>,
) -> Result<(Vec<TxgHit>, bool)> {
    let Some(router) = cache.ensure_router(router_path, missing)? else {
        return Ok((Vec::new(), false));
    };
    let (norm_pref, admin_ctx_opt) = match comma_admin {
        Some((p, a)) => (p.clone(), Some(a.as_str())),
        None => (normalize_attribute(trimmed), None),
    };
    let hot_cap = if focus_pt.is_none() { 16 } else { 6 };
    let full_cap = if focus_pt.is_none() { 6 } else { 3 };
    let admin_hits = collect_router_admin_prefix_rows(
        router_path,
        &router,
        &norm_pref,
        (hot_cap, full_cap),
        false,
        cache,
        missing,
    )?;

    let mut ctx_shards = ShardSet::default();
    let mut ctx_admin_rows: Vec<RouterAdminRow> = Vec::new();
    if let Some(actx) = admin_ctx_opt {
        ctx_admin_rows = collect_router_admin_prefix_rows(
            router_path,
            &router,
            actx,
            (2, 2),
            true,
            cache,
            missing,
        )?;
        for r in &ctx_admin_rows {
            ctx_shards.insert(r.shard_idx);
        }
    }
    if !missing.is_empty() || admin_hits.is_empty() {
        return Ok((Vec::new(), false));
    }

    let is_3letter_ascii =
        norm_pref.len() == 3 && norm_pref.bytes().all(|b| b.is_ascii_alphabetic());
    let mut results: Vec<TxgHit> = admin_hits
        .into_iter()
        .filter_map(|r| {
            let mut ctx_bonus = 0.0;
            let mut label = r.display_name.clone();
            if let Some(actx) = admin_ctx_opt {
                let same_shard = ctx_shards.contains(r.shard_idx);
                let name_has = r.name_norm.contains(actx);
                if !same_shard && !name_has {
                    return None;
                }
                ctx_bonus = 2.5;
                if let Some(ctx_row) = ctx_admin_rows
                    .iter()
                    .filter(|c| c.shard_idx == r.shard_idx)
                    .max_by_key(|c| c.pop_q8)
                {
                    if !label
                        .to_ascii_lowercase()
                        .contains(&ctx_row.display_name.to_ascii_lowercase())
                    {
                        label = format!("{}, {}", r.display_name, ctx_row.display_name);
                    }
                }
            }
            let pop = (r.pop_q8 as f64) / 255.0;
            let is_metro_code_hit = r.name_norm != norm_pref
                && texspace_text::expand_metro_and_territory_code(&norm_pref)
                    .contains(&r.name_norm.as_str())
                && is_macro_admin_layer(r.layer);
            let completeness = if is_metro_code_hit {
                1.0
            } else {
                (norm_pref.len() as f64 / r.name_norm.len().max(1) as f64).min(1.0)
            };
            let (comp_w, pop_w, poi_b) = if focus_pt.is_none() {
                let pb = if matches!(r.layer, LAYER_CAMPUS | LAYER_LANDMARK) && pop >= 0.72 {
                    0.35
                } else {
                    0.0
                };
                (0.45, 3.5, pb)
            } else {
                (1.0, 3.0, 0.0)
            };
            // On exact 3-letter ASCII IATA codes (e.g. "sfo", "lax", "jfk", "lhr"), boost major
            // global hub airports above local 3-letter prefix venues/shops, and demote obscure
            // ISO-3166-2 region codes whose display name does not even start with the typed prefix
            // (e.g. Trinidad & Tobago's "San Fernando" under code "sfo"). Also elevate unambiguous
            // non-prefix metro/territory codes (e.g. "nyc" -> New York, "sf" -> San Francisco).
            let iata_adj = if (is_metro_code_hit
                && texspace_text::is_non_prefix_metro_code(&norm_pref)
                && pop >= 0.78)
                || (is_3letter_ascii
                    && r.name_norm == norm_pref
                    && texspace_text::is_non_prefix_metro_code(&norm_pref)
                    && r.layer == LAYER_LOCALITY
                    && pop >= 0.82)
            {
                if focus_pt.is_some() { 2.2 } else { 0.65 }
            } else if is_3letter_ascii && r.name_norm == norm_pref {
                if r.layer == LAYER_CAMPUS && pop >= 0.78 && name_mentions_airport(&r.display_name)
                {
                    if focus_pt.is_some() { 2.4 } else { 0.4 }
                } else if r.layer == LAYER_REGION
                    && !normalize_attribute(&r.display_name).starts_with(&norm_pref)
                {
                    -1.2
                } else {
                    0.0
                }
            } else {
                0.0
            };
            let score = 3.6
                + completeness * comp_w
                + pop * pop_w
                + poi_b
                + iata_adj
                + ctx_bonus
                + focus_proximity_bias(focus_pt, r.lat, r.lon);
            let shard_id = router
                .shards
                .get(r.shard_idx as usize)
                .map(|s| s.shard_id.clone())
                .unwrap_or_default();
            let highlights = compute_highlights(&label, trimmed);
            Some(TxgHit {
                label,
                name: r.display_name,
                lat: r.lat,
                lon: r.lon,
                layer: layer_name(r.layer).to_string(),
                match_level: layer_name(r.layer).to_string(),
                confidence: (score / 8.5).clamp(0.30, 0.96),
                score,
                shard_id,
                highlights,
                matched_tokens: vec![norm_pref.clone()],
                ..TxgHit::default()
            })
        })
        .collect();
    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    let deduped = dedupe_txg_hits(results, limit);
    let early_return = if comma_admin.is_some() {
        !deduped.is_empty()
    } else if let Some((fla, flo)) = focus_pt {
        // Only short-circuit focused autocomplete on short (<=4 char) admin-only matches so
        // street-first / address / local POI prefixes always probe the focused shard!
        norm_pref.len() <= 4
            && deduped.len() >= limit
            && deduped.iter().all(|h| {
                matches!(
                    h.layer.as_str(),
                    "locality" | "macrohood" | "neighbourhood" | "region" | "country"
                ) && haversine_meters(fla, flo, h.lat, h.lon) <= 15_000.0
            })
    } else {
        deduped.len() >= limit
            && deduped[0].score >= 6.8
            && deduped.iter().take(limit).all(|h| h.score >= 5.6)
    };
    Ok((deduped, early_return))
}

fn route_autocomplete_shards(
    target: &TxgTarget,
    ac: &mut AutocompleteCtx<'_>,
    router_admin_results: &[TxgHit],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<(String, Option<u32>)>> {
    let has_leading_hn = ac.leading_hn.is_some();
    let street_prefix = ac.street_prefix;
    let prefix_variants = ac.prefix_variants;
    let ctx_prefix = ac.ctx_prefix;
    let derived_focus_pt = &mut ac.focus_pt;
    match target {
        TxgTarget::SingleShard { shard_path } => Ok(vec![(shard_path.clone(), None)]),
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, missing)? else {
                return Ok(Vec::new());
            };
            if let Some((fla, flo)) = *derived_focus_pt {
                return Ok(pick_shard_for_point(&router.shards, fla, flo)
                    .map(|sd| vec![(sd.rel_path.clone(), Some(sd.shard_root_end))])
                    .unwrap_or_default());
            }

            let mut bm = ShardSet::default();
            let mut shard_match_score: HashMap<usize, f64> = HashMap::new();
            let mut seen_router_blocks: HashSet<u64> = HashSet::new();
            let router_blk_cap = if has_leading_hn { 14 } else { 12 };
            for vp in prefix_variants {
                for f in find_str_prefix_fences(&router.attr_fences, vp, router_blk_cap) {
                    if !seen_router_blocks.insert(f.block.offset) {
                        continue;
                    }
                    if let Some(rows) = cache.get_router_attr_block(
                        router_path,
                        router.compression,
                        f.block,
                        missing,
                    )? {
                        for r in rows.iter() {
                            if !prefix_variants.iter().any(|p| r.attr_norm.starts_with(p)) {
                                continue;
                            }
                            bm.union_with(&r.shard_set);
                            let scnt = r.shard_set.len().max(1) as f64;
                            let exact_b = if prefix_variants.contains(&r.attr_norm) {
                                2.2
                            } else {
                                1.0 / (1.0
                                    + (r.attr_norm.len().saturating_sub(street_prefix.len())) as f64
                                        * 0.15)
                            };
                            let st_mult = if has_leading_hn {
                                if attr_has_street_suffix(&r.attr_norm) { 2.5 } else { 0.4 }
                            } else {
                                1.0
                            };
                            if scnt <= 20.0 {
                                for sid in r.shard_set.iter() {
                                    *shard_match_score.entry(sid as usize).or_insert(0.0) +=
                                        exact_b * st_mult / scnt.sqrt();
                                }
                            }
                            for &(sid, pop_u8) in &r.top_shards {
                                let p = (pop_u8 as f64) / 255.0;
                                *shard_match_score.entry(sid as usize).or_insert(0.0) +=
                                    exact_b * p * p * 4.0;
                            }
                        }
                    }
                }
            }

            let mut admin_matches: Vec<RouterAdminRow> = if let Some(ctx) = ctx_prefix {
                if ctx.len() >= 2 {
                    collect_router_admin_prefix_rows(
                        router_path,
                        &router,
                        ctx,
                        (2, 2),
                        true,
                        cache,
                        missing,
                    )?
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            if !missing.is_empty() {
                return Ok(Vec::new());
            }

            let mut chosen: Vec<usize> = Vec::new();
            if !admin_matches.is_empty() {
                admin_matches.sort_by(|a, b| {
                    let a_in = bm.is_empty() || bm.contains(a.shard_idx);
                    let b_in = bm.is_empty() || bm.contains(b.shard_idx);
                    let a_major_loc = has_leading_hn && a.layer == LAYER_LOCALITY && a.pop_q8 >= 210;
                    let b_major_loc = has_leading_hn && b.layer == LAYER_LOCALITY && b.pop_q8 >= 210;
                    b_in.cmp(&a_in)
                        .then_with(|| b_major_loc.cmp(&a_major_loc))
                        .then_with(|| b.pop_q8.cmp(&a.pop_q8))
                        .then_with(|| a.name_norm.len().cmp(&b.name_norm.len()))
                });
                let best = &admin_matches[0];
                *derived_focus_pt = Some((best.lat, best.lon));
                for m in admin_matches.iter().take(4) {
                    let idx = m.shard_idx as usize;
                    if idx < router.shards.len() && !chosen.contains(&idx) {
                        chosen.push(idx);
                        if chosen.len() >= 2 {
                            break;
                        }
                    }
                }
            } else if !bm.is_empty() {
                for h in router_admin_results.iter().take(4) {
                    if let Some(sidx) = router.shards.iter().position(|s| s.shard_id == h.shard_id) {
                        bm.insert(sidx as u16);
                        *shard_match_score.entry(sidx).or_insert(0.0) += h.score * 0.6;
                    }
                }
                let mut cand_idxs: Vec<usize> = bm
                    .iter()
                    .map(|i| i as usize)
                    .filter(|&i| i < router.shards.len())
                    .collect();
                cand_idxs.sort_unstable_by(|&a, &b| {
                    let sa = shard_match_score.get(&a).copied().unwrap_or(0.0);
                    let sb = shard_match_score.get(&b).copied().unwrap_or(0.0);
                    let pa = sa + (shard_prominence(&router.shards[a]) / 1e6).min(0.6);
                    let pb = sb + (shard_prominence(&router.shards[b]) / 1e6).min(0.6);
                    pb.total_cmp(&pa).then_with(|| {
                        shard_prominence(&router.shards[b])
                            .total_cmp(&shard_prominence(&router.shards[a]))
                    })
                });
                cand_idxs.truncate(if has_leading_hn { 10 } else { 6 });
                chosen = cand_idxs;
            } else if !router.shards.is_empty() {
                chosen.push(0);
            }
            Ok(chosen
                .into_iter()
                .filter_map(|idx| router.shards.get(idx))
                .map(|sd| (sd.rel_path.clone(), Some(sd.shard_root_end)))
                .collect())
        }
    }
}

fn load_autocomplete_shard_stage1(
    shard_path: String,
    root: Arc<ShardRoot>,
    ac: &AutocompleteCtx<'_>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<ShardStage1> {
    let leading_hn = ac.leading_hn;
    let street_prefix = ac.street_prefix;
    let prefix_variants = ac.prefix_variants;
    let focus_pt = ac.focus_pt;
    let focus_fp = ac.focus_fp.as_ref();
    let mut seen_attr_blocks: HashSet<u64> = HashSet::new();
    let mut matching_attrs: Vec<AttrRow> = Vec::new();
    let mut fallback_attrs: Vec<AttrRow> = Vec::new();
    let shard_blk_cap = if leading_hn.is_some() {
        if focus_pt.is_some() && street_prefix.len() >= 6 {
            32
        } else {
            14
        }
    } else if focus_pt.is_some() {
        12
    } else {
        6
    };
    for vp in prefix_variants {
        for f in find_str_prefix_fences(&root.attr_fences, vp, shard_blk_cap) {
            if !seen_attr_blocks.insert(f.block.offset) {
                continue;
            }
            if let Some(rows) =
                cache.get_shard_attr_block(&shard_path, root.compression, f.block, missing)?
            {
                for r in rows.iter() {
                    if prefix_variants.iter().any(|p| r.norm.starts_with(p)) {
                        if let Some(ffp) = focus_fp {
                            if r.footprint.overlaps(ffp) {
                                matching_attrs.push(r.clone());
                            } else if fallback_attrs.len() < 32 {
                                fallback_attrs.push(r.clone());
                            }
                        } else {
                            matching_attrs.push(r.clone());
                        }
                    }
                }
            }
        }
    }
    let used_fallback = matching_attrs.is_empty() && !fallback_attrs.is_empty();
    if used_fallback {
        matching_attrs = fallback_attrs;
    }
    let inner_vp_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 5_000.0, 8));
    if leading_hn.is_some() {
        matching_attrs.sort_by(|a, b| {
            let a_near = inner_vp_fp
                .as_ref()
                .is_some_and(|fp| a.footprint.overlaps(fp));
            let b_near = inner_vp_fp
                .as_ref()
                .is_some_and(|fp| b.footprint.overlaps(fp));
            let a_verb = !street_prefix.is_empty() && a.norm.starts_with(street_prefix);
            let b_verb = !street_prefix.is_empty() && b.norm.starts_with(street_prefix);
            b_near
                .cmp(&a_near)
                .then_with(|| attr_has_street_suffix(&b.norm).cmp(&attr_has_street_suffix(&a.norm)))
                .then_with(|| b_verb.cmp(&a_verb))
                .then_with(|| a.norm.len().cmp(&b.norm.len()))
                .then_with(|| b.entity_count.cmp(&a.entity_count))
        });
        matching_attrs.truncate(if focus_pt.is_some() { 96 } else { 24 });
    } else if focus_pt.is_none() {
        let pref_has_st = attr_has_street_suffix(street_prefix);
        matching_attrs.sort_by(|a, b| {
            let a_non_st = pref_has_st || !attr_has_street_suffix(&a.norm);
            let b_non_st = pref_has_st || !attr_has_street_suffix(&b.norm);
            let a_exact = a.norm == street_prefix;
            let b_exact = b.norm == street_prefix;
            b_non_st
                .cmp(&a_non_st)
                .then_with(|| b_exact.cmp(&a_exact))
                .then_with(|| a.norm.len().cmp(&b.norm.len()))
                .then_with(|| b.entity_count.cmp(&a.entity_count))
        });
        matching_attrs.truncate(32);
    } else {
        matching_attrs.sort_by(|a, b| {
            let a_near = inner_vp_fp
                .as_ref()
                .is_some_and(|fp| a.footprint.overlaps(fp));
            let b_near = inner_vp_fp
                .as_ref()
                .is_some_and(|fp| b.footprint.overlaps(fp));
            b_near
                .cmp(&a_near)
                .then_with(|| a.norm.len().cmp(&b.norm.len()))
                .then_with(|| b.entity_count.cmp(&a.entity_count))
        });
        matching_attrs.truncate(48);
    }

    let macros = cache
        .get_shard_admin_names(&shard_path, root.compression, root.admin_names_block, missing)?
        .unwrap_or_default();

    let viewport_ents = if let Some(fpt) = focus_pt {
        scan_viewport_ents(&shard_path, &root, ac, fpt, cache, missing)?
    } else {
        Vec::new()
    };

    let rgeo_hn_hits = match (focus_pt, leading_hn) {
        (Some(fpt), Some(hn)) if !root.rgeo_fences.is_empty() => {
            scan_rgeo_hn_hits(&shard_path, &root, &macros, ac, (hn, fpt), cache, missing)?
        }
        _ => Vec::new(),
    };

    Ok(ShardStage1 {
        shard_path,
        root,
        matching_attrs,
        used_fallback,
        macros,
        viewport_ents,
        rgeo_hn_hits,
    })
}

fn scan_viewport_ents(
    shard_path: &str,
    root: &ShardRoot,
    ac: &AutocompleteCtx<'_>,
    (fla, flo): (f64, f64),
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<TxgEntity>> {
    let has_leading_hn = ac.leading_hn.is_some();
    let street_prefix = ac.street_prefix;
    let pref_nodir = ac.pref_nodir;
    let prefix_variants = ac.prefix_variants;
    let p_cell = s2_cell_l30(fla, flo);
    let vp_radius_m = if has_leading_hn { 4_500.0 } else { 4_000.0 };
    let mut vp_fences: Vec<EntFence> = Vec::new();
    let vp_cap_n = 96;
    let vp_per_cell = 12;
    for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
        push_unique_fence(&mut vp_fences, ef, vp_cap_n, |f| f.block.offset);
    }
    for &(rad_m, max_cells) in &[(600.0_f64, 6usize), (1_500.0, 6), (vp_radius_m, 8)] {
        let vp_cap = cover_point(fla, flo, rad_m, max_cells);
        collect_s2_fences_for_cells(
            &mut vp_fences,
            vp_cap.cells(),
            vp_per_cell,
            vp_cap_n,
            |lo, hi, lim| root.find_ent_blocks_for_s2_range(lo, hi, lim),
            |f| f.block.offset,
        );
    }

    let mut vp_poi_fences: Vec<PoiFence> = Vec::new();
    if !has_leading_hn && !root.poi_fences.is_empty() {
        for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
            push_unique_fence(&mut vp_poi_fences, pf, 40, |f| f.block.offset);
        }
        for &(rad_m, max_cells) in &[(2_000.0_f64, 6usize), (8_000.0, 8)] {
            let cap = cover_point(fla, flo, rad_m, max_cells);
            collect_s2_fences_for_cells(
                &mut vp_poi_fences,
                cap.cells(),
                6,
                40,
                |lo, hi, lim| root.find_poi_blocks_for_s2_range(lo, hi, lim),
                |f| f.block.offset,
            );
        }
    }

    let sp_is_ascii = street_prefix.is_ascii();
    let matches_vp_entity = |e: &TxgEntity, max_r: f64| -> bool {
        if has_leading_hn {
            if e.layer != LAYER_STREET || (e.flags & ENT_FLAG_HAS_ADDRS) == 0 {
                return false;
            }
        } else if !matches!(
            e.layer,
            LAYER_LOCALITY
                | LAYER_MACROHOOD
                | LAYER_NEIGHBOURHOOD
                | LAYER_STREET
                | LAYER_CAMPUS
                | LAYER_LANDMARK
                | LAYER_VENUE
        ) {
            return false;
        }
        if haversine_meters(fla, flo, e.lat, e.lon) > max_r {
            return false;
        }
        if street_prefix.is_empty() {
            return true;
        }
        let sn = normalize_attribute(&e.name);
        let sn_nodir = strip_directional_affix(&sn);
        let sn_norom = strip_romance_street_connectors(&sn);
        let sn_noart = sn
            .strip_prefix("the ")
            .or_else(|| sn.strip_prefix("la "))
            .or_else(|| sn.strip_prefix("le "))
            .or_else(|| sn.strip_prefix("el "));
        let direct_ok = prefix_variants.iter().any(|vp| {
            sn.starts_with(vp)
                || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(vp))
                || sn_norom.as_deref().is_some_and(|nr| nr.starts_with(vp))
                || sn_noart.is_some_and(|na| na.starts_with(vp))
        }) || pref_nodir.is_some_and(|np| {
            !np.is_empty()
                && (sn.starts_with(np)
                    || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(np)))
        });
        if direct_ok {
            return true;
        }
        if sp_is_ascii && !e.name.is_ascii() {
            for rom in romanize_to_latin_variants(&e.name) {
                let rn = normalize_attribute(&rom);
                if prefix_variants.iter().any(|vp| rn.starts_with(vp)) {
                    return true;
                }
            }
        }
        false
    };

    let mut viewport_ents: Vec<TxgEntity> = Vec::new();
    let mut seen_vp_hids: HashSet<u32> = HashSet::new();
    for ef in vp_fences {
        if let Some(rows) = cache.get_shard_ent_block(shard_path, root.compression, ef, missing)? {
            for e in rows.iter() {
                if matches_vp_entity(e, vp_radius_m + 800.0) && seen_vp_hids.insert(e.hilbert_id) {
                    viewport_ents.push(e.clone());
                }
            }
        }
    }
    for pf in vp_poi_fences {
        if let Some(rows) = cache.get_shard_poi_block(shard_path, root.compression, pf, missing)? {
            for e in rows.iter() {
                if matches_vp_entity(e, 8_500.0) && seen_vp_hids.insert(e.hilbert_id) {
                    viewport_ents.push(e.clone());
                }
            }
        }
    }
    Ok(viewport_ents)
}

fn scan_rgeo_hn_hits(
    shard_path: &str,
    root: &ShardRoot,
    macros: &[TxgAdmin],
    ac: &AutocompleteCtx<'_>,
    (hn, (fla, flo)): (&str, (f64, f64)),
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<TxgHit>> {
    let trimmed = ac.trimmed;
    let street_prefix = ac.street_prefix;
    let prefix_variants = ac.prefix_variants;
    let p_cell = s2_cell_l30(fla, flo);
    let mut rgeo_fences: Vec<RgeoFence> = Vec::new();
    let p_idx = root.rgeo_fences.partition_point(|f| f.last_s2_cell < p_cell);
    for offset in [0isize, -1, 1] {
        let ni = p_idx as isize + offset;
        if ni >= 0 && (ni as usize) < root.rgeo_fences.len() {
            push_unique_fence(
                &mut rgeo_fences,
                root.rgeo_fences[ni as usize],
                8,
                |f| f.block.offset,
            );
        }
    }
    for &(rad_m, max_cells, per_cell, ring_cap) in &[
        (600.0_f64, 6usize, 4usize, 14usize),
        (1_500.0, 8, 6, 40),
        (2_500.0, 8, 4, 64),
    ] {
        let cap = cover_point(fla, flo, rad_m, max_cells);
        collect_s2_fences_for_cells(
            &mut rgeo_fences,
            cap.cells(),
            per_cell,
            ring_cap,
            |lo, hi, lim| root.find_rgeo_tiles_for_s2_range(lo, hi, lim),
            |f| f.block.offset,
        );
    }

    let mut hits = Vec::new();
    for rf in rgeo_fences {
        if let Some(tile) =
            cache.get_shard_rgeo_tile(shard_path, root.compression, rf.block, missing)?
        {
            for a in &tile.addrs {
                let hn_n = normalize_housenumber(&a.housenumber);
                let exact_hn = hn_n == hn;
                let pref_hn = !exact_hn && street_prefix.is_empty() && hn_n.starts_with(hn);
                if (!exact_hn && !pref_hn) || haversine_meters(fla, flo, a.lat, a.lon) > 2_800.0 {
                    continue;
                }
                let Some(st) = tile.streets.get(a.street_idx as usize) else {
                    continue;
                };
                let sn = normalize_attribute(&st.name);
                if !street_prefix.is_empty() {
                    let sn_nodir = strip_directional_affix(&sn);
                    let sn_norom = strip_romance_street_connectors(&sn);
                    let ok_st = prefix_variants.iter().any(|vp| {
                        sn.starts_with(vp)
                            || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(vp))
                            || sn_norom.as_deref().is_some_and(|nr| nr.starts_with(vp))
                    });
                    if !ok_st {
                        continue;
                    }
                }
                let mut comps = resolve_txg_admin_for_entity(
                    macros,
                    &[],
                    a.lat,
                    a.lon,
                    st.parent_admins,
                    a.locality_override,
                );
                if !a.postcode.is_empty() {
                    comps.postcode = Some(a.postcode.clone());
                }
                comps.housenumber = Some(a.housenumber.clone());
                comps.street = Some(st.name.clone());
                let name = format!("{} {}", a.housenumber, st.name);
                let label = format_address_label(&name, &comps);
                let highlights = compute_highlights(&label, trimmed);
                let st_comp = if street_prefix.is_empty() {
                    0.0
                } else {
                    (street_prefix.len() as f64 / sn.len().max(1) as f64).min(1.0)
                };
                let verb_b = if !street_prefix.is_empty() && sn.starts_with(street_prefix) {
                    0.75
                } else {
                    0.0
                };
                let d_km = haversine_meters(fla, flo, a.lat, a.lon) / 1000.0;
                let vp_tight_b = 0.85 / (1.0 + d_km / 2.0);
                let score = (if exact_hn { 6.2 } else { 5.2 })
                    + st_comp * 1.4
                    + verb_b
                    + vp_tight_b
                    + focus_proximity_bias(Some((fla, flo)), a.lat, a.lon);
                hits.push(TxgHit {
                    label,
                    name,
                    lat: a.lat,
                    lon: a.lon,
                    layer: if a.is_parcel { "parcel" } else { "address" }.to_string(),
                    match_level: if a.is_parcel { "parcel" } else { "rooftop" }.to_string(),
                    confidence: (score / 9.5).clamp(0.45, 0.99),
                    score,
                    shard_id: root.shard_id.clone(),
                    housenumber: Some(a.housenumber.clone()),
                    apn: (!a.apn.is_empty()).then(|| a.apn.clone()),
                    postcode: comps.postcode.clone(),
                    highlights,
                    matched_tokens: vec![hn.to_string()],
                    components: Some(comps),
                    ..TxgHit::default()
                });
            }
        }
    }
    Ok(hits)
}

fn load_autocomplete_entities(
    mut stage1: Vec<ShardStage1>,
    ac: &AutocompleteCtx<'_>,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<(Vec<TxgHit>, Vec<ShardStage2>)> {
    let has_leading_hn = ac.leading_hn.is_some();
    let street_prefix = ac.street_prefix;
    let focus_pt = ac.focus_pt;
    let focus_fp = ac.focus_fp.as_ref();
    let mut rgeo_results: Vec<TxgHit> = Vec::new();
    for s1 in &mut stage1 {
        rgeo_results.append(&mut s1.rgeo_hn_hits);
    }
    let inner_focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 5_000.0, 8));
    let mut stage2_hids: Vec<(ShardStage1, Vec<u32>)> = Vec::with_capacity(stage1.len());
    for s1 in stage1 {
        let local_focus_ranges = (!s1.used_fallback)
            .then(|| inner_focus_fp.as_ref().map(footprint_to_ranges))
            .flatten();
        let focus_ranges = (!s1.used_fallback)
            .then(|| focus_fp.map(footprint_to_ranges))
            .flatten();
        let mut cand_hids: Vec<u32> = Vec::new();
        let mut seen_cands: HashSet<u32> = HashSet::new();
        let range_tiers: Vec<Option<&[(u64, u64)]>> =
            match (local_focus_ranges.as_deref(), focus_ranges.as_deref()) {
                (Some(lr), Some(fr)) => vec![Some(lr), Some(fr)],
                (None, Some(fr)) => vec![Some(fr)],
                _ => vec![None],
            };
        let max_cands = if focus_pt.is_some() && has_leading_hn {
            256
        } else if focus_pt.is_some() {
            128
        } else {
            64
        };
        let chunk_cap = if focus_pt.is_some() { 8 } else { 4 };
        for a in &s1.matching_attrs {
            if cand_hids.len() >= max_cands {
                break;
            }
            match &a.postings {
                AttrPostings::Inline(pairs) => {
                    let mut added_attr = 0usize;
                    for tier in &range_tiers {
                        for &(c, hid) in pairs {
                            if tier.is_none_or(|fr| cell_overlaps_ranges(c, fr))
                                && seen_cands.insert(hid)
                            {
                                cand_hids.push(hid);
                                added_attr += 1;
                                if added_attr >= 16 || cand_hids.len() >= max_cands {
                                    break;
                                }
                            }
                        }
                        if added_attr >= 16 || cand_hids.len() >= max_cands {
                            break;
                        }
                    }
                }
                AttrPostings::SpilledPages(pages) => {
                    let mut added_attr = 0usize;
                    let per_attr_cap = if focus_pt.is_some() && has_leading_hn { 32 } else { 16 };
                    for tier in &range_tiers {
                        let mut chunks = 0usize;
                        for p in pages {
                            if let Some(fr) = tier {
                                if !block_overlaps_ranges(p.first_s2_cell, p.last_s2_cell, fr) {
                                    continue;
                                }
                            }
                            chunks += 1;
                            if chunks > chunk_cap {
                                break;
                            }
                            if let Some(lists) = cache.get_shard_post_page(
                                &s1.shard_path,
                                s1.root.compression,
                                p.page,
                                missing,
                            )? {
                                if let Some(pairs) = lists.get(p.sub_idx as usize) {
                                    for &(c, hid) in pairs {
                                        if tier.is_none_or(|fr| cell_overlaps_ranges(c, fr))
                                            && seen_cands.insert(hid)
                                        {
                                            cand_hids.push(hid);
                                            added_attr += 1;
                                            if added_attr >= per_attr_cap
                                                || cand_hids.len() >= max_cands
                                            {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            if added_attr >= per_attr_cap || cand_hids.len() >= max_cands {
                                break;
                            }
                        }
                        if added_attr >= per_attr_cap || cand_hids.len() >= max_cands {
                            break;
                        }
                    }
                }
            }
        }
        cand_hids.truncate(max_cands);
        cand_hids.sort_unstable();
        stage2_hids.push((s1, cand_hids));
    }
    if !missing.is_empty() {
        return Ok((rgeo_results, Vec::new()));
    }

    let mut stage2: Vec<ShardStage2> = Vec::with_capacity(stage2_hids.len());
    for (s1, cand_hids) in stage2_hids {
        let mut ents: Vec<TxgEntity> = Vec::new();
        let mut seen_ent_blocks: HashSet<u64> = HashSet::new();
        for &hid in &cand_hids {
            if let Some(ef) = s1.root.find_ent_block_by_id(hid) {
                if seen_ent_blocks.insert(ef.block.offset) {
                    if let Some(rows) = cache.get_shard_ent_block(
                        &s1.shard_path,
                        s1.root.compression,
                        ef,
                        missing,
                    )? {
                        for e in rows.iter() {
                            if cand_hids.binary_search(&e.hilbert_id).is_ok() {
                                ents.push(e.clone());
                            }
                        }
                    }
                }
            }
        }
        if !s1.viewport_ents.is_empty() {
            let mut seen_hids: HashSet<u32> = ents.iter().map(|e| e.hilbert_id).collect();
            for ve in s1.viewport_ents {
                if seen_hids.insert(ve.hilbert_id) {
                    ents.push(ve);
                }
            }
        }
        if has_leading_hn {
            ents.retain(|e| e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS) != 0);
        }
        ents.sort_by(|a, b| {
            let rank_ent = |e: &TxgEntity| -> f64 {
                let (elat, elon) = if e.layer == LAYER_STREET
                    && focus_pt.is_some()
                    && !e.polyline.is_empty()
                {
                    snap_street_to_focus(&[e], focus_pt)
                } else {
                    (e.lat, e.lon)
                };
                let en = normalize_attribute(&e.name);
                let comp = if street_prefix.is_empty() {
                    0.0
                } else {
                    (street_prefix.len() as f64 / en.len().max(1) as f64).min(1.0)
                };
                let verbatim_b = if !street_prefix.is_empty() && en.starts_with(street_prefix) {
                    0.45
                } else {
                    0.0
                };
                let adj = if has_leading_hn {
                    comp * 1.1 + verbatim_b
                } else if e.layer == LAYER_VENUE && e.popularity() <= 0.55 {
                    comp * 0.9 - 0.30
                } else if focus_pt.is_some() && e.layer == LAYER_STREET {
                    comp * 1.4 + verbatim_b + 0.15
                } else if focus_pt.is_some() {
                    comp * 1.2 + verbatim_b
                } else {
                    0.0
                };
                e.popularity() + adj + focus_proximity_bias(focus_pt, elat, elon)
            };
            rank_ent(b).total_cmp(&rank_ent(a))
        });
        let cap = if has_leading_hn && street_prefix.len() < 2 {
            112
        } else if has_leading_hn {
            if focus_pt.is_none() { 32 } else { 112 }
        } else if focus_pt.is_none() {
            20
        } else {
            64
        };
        ents.truncate(cap);
        stage2.push(ShardStage2 {
            shard_path: s1.shard_path,
            root: s1.root,
            macros: s1.macros,
            ents,
        });
    }
    Ok((rgeo_results, stage2))
}

fn load_autocomplete_addrs_and_locals(
    stage2: Vec<ShardStage2>,
    cache: &mut TxgCache,
    leading_hn: Option<&str>,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<ShardStage3>> {
    let hn_key_opt = leading_hn.map(hn_sort_key);
    let mut stage3: Vec<ShardStage3> = Vec::with_capacity(stage2.len());
    for s2 in stage2 {
        let mut addr_map: HashMap<u32, Vec<TxgAddr>> = HashMap::new();
        let mut locals: Vec<TxgAdmin> = Vec::new();
        let mut seen_admin_blocks: HashSet<u64> = HashSet::new();

        for e in &s2.ents {
            if leading_hn.is_some() && e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0)
            {
                let mut rows_out = Vec::new();
                for af in s2.root.find_addr_blocks(e.hilbert_id, hn_key_opt, 3) {
                    if let Some(rows) = cache.get_shard_addr_block(
                        &s2.shard_path,
                        s2.root.compression,
                        af.block,
                        missing,
                    )? {
                        for a in rows.iter() {
                            if a.street_hilbert_id == e.hilbert_id {
                                rows_out.push(a.clone());
                            }
                        }
                    }
                }
                addr_map.insert(e.hilbert_id, rows_out);
            }
            let fp = cover_point(e.lat, e.lon, 3_000.0, 4);
            for &c in fp.cells() {
                let cid = CellId(c);
                for af in s2.root.find_admin_blocks_for_s2_range(
                    cid.range_min().0,
                    cid.range_max().0,
                    1,
                ) {
                    if seen_admin_blocks.len() < 6 && seen_admin_blocks.insert(af.block.offset) {
                        if let Some(rows) = cache.get_shard_admin_block(
                            &s2.shard_path,
                            s2.root.compression,
                            af.block,
                            missing,
                        )? {
                            locals.extend(rows.iter().cloned());
                        }
                    }
                }
            }
        }
        stage3.push((s2, addr_map, locals));
    }
    Ok(stage3)
}

fn score_autocomplete_candidates(
    stage3: &[ShardStage3],
    ac: &AutocompleteCtx<'_>,
    results: &mut Vec<TxgHit>,
) {
    let trimmed = ac.trimmed;
    let leading_hn = ac.leading_hn;
    let street_prefix = ac.street_prefix;
    let ctx_prefix = ac.ctx_prefix;
    let focus_pt = ac.focus_pt;
    for (s2, addr_map, locals) in stage3 {
        if let Some(hn) = leading_hn {
            let hn_cands = [hn.to_string()];
            let mut by_street_name: HashMap<String, Vec<&TxgEntity>> = HashMap::new();
            for e in &s2.ents {
                if e.layer == LAYER_STREET {
                    by_street_name
                        .entry(normalize_attribute(&e.name))
                        .or_default()
                        .push(e);
                }
            }
            for segs_for_name in by_street_name.into_values() {
                for cluster in cluster_street_segments(segs_for_name, 3_500.0) {
                    let mut pooled_addrs: Vec<&TxgAddr> = Vec::new();
                    for st in &cluster {
                        if let Some(rows) = addr_map.get(&st.hilbert_id) {
                            pooled_addrs.extend(rows.iter());
                        }
                    }
                    let Some(mut raw_hit) = resolve_house_pooled(
                        &cluster,
                        &hn_cands,
                        &pooled_addrs,
                        &[],
                        focus_pt,
                        None,
                    ) else {
                        continue;
                    };
                    // Multi-commune/long roads in dense metros often reset house numbers at each
                    // commune boundary; if a focused typeahead street passes near `focus_pt`
                    // (`<= 2 km`) yet `resolve_house_pooled` jumped to an exact rooftop `> 2.5 km`
                    // away in another commune, prefer local address resolution near `focus_pt`.
                    if let Some((fla, flo)) = focus_pt {
                        let raw_d = match &raw_hit {
                            HouseHit::Parcel(a, _, _)
                            | HouseHit::RangedParcel(a)
                            | HouseHit::Rooftop(a, _) => haversine_meters(fla, flo, a.lat, a.lon),
                            HouseHit::Interpolated { lat, lon, .. }
                            | HouseHit::StreetSnap { lat, lon } => {
                                haversine_meters(fla, flo, *lat, *lon)
                            }
                        };
                        if raw_d > 2_500.0 && !pooled_addrs.is_empty() {
                            let (sla, slo) = snap_street_to_focus(&cluster, focus_pt);
                            if haversine_meters(fla, flo, sla, slo) <= 2_000.0 {
                                let local_addrs: Vec<&TxgAddr> = pooled_addrs
                                    .iter()
                                    .copied()
                                    .filter(|a| haversine_meters(fla, flo, a.lat, a.lon) <= 2_500.0)
                                    .collect();
                                if local_addrs.len() >= 2 {
                                    if let Some(local_hit) = resolve_house_pooled(
                                        &cluster,
                                        &hn_cands,
                                        &local_addrs,
                                        &[],
                                        focus_pt,
                                        None,
                                    ) {
                                        let loc_d = match &local_hit {
                                            HouseHit::Parcel(a, _, _)
                                            | HouseHit::RangedParcel(a)
                                            | HouseHit::Rooftop(a, _) => {
                                                haversine_meters(fla, flo, a.lat, a.lon)
                                            }
                                            HouseHit::Interpolated { lat, lon, .. }
                                            | HouseHit::StreetSnap { lat, lon } => {
                                                haversine_meters(fla, flo, *lat, *lon)
                                            }
                                        };
                                        if loc_d <= 2_500.0 {
                                            raw_hit = local_hit;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if street_prefix.len() < 2
                        && !matches!(raw_hit, HouseHit::Parcel(_, _, _) | HouseHit::Rooftop(_, _))
                    {
                        continue;
                    }
                    let winning_hid = match &raw_hit {
                        HouseHit::Parcel(a, _, _) | HouseHit::RangedParcel(a) | HouseHit::Rooftop(a, _) => {
                            Some(a.street_hilbert_id)
                        }
                        _ => None,
                    };
                    let hit = unpack_house_hit(Some(raw_hit), &cluster, focus_pt, None, false, true);
                    let (layer, match_level) = hit.reported_precision();
                    let e = winning_hid
                        .and_then(|whid| cluster.iter().copied().find(|st| st.hilbert_id == whid))
                        .unwrap_or(cluster[0]);
                    let mut comps = resolve_txg_admin_for_entity(
                        &s2.macros,
                        locals,
                        hit.lat,
                        hit.lon,
                        e.parent_admins,
                        hit.locality_override,
                    );
                    if comps.postcode.is_none() {
                        comps.postcode = hit.postcode;
                    }
                    comps.housenumber = (!hit.is_street_snap).then(|| hn.to_string());
                    comps.street = Some(e.name.clone());
                    let name = if hit.is_street_snap {
                        e.name.clone()
                    } else {
                        format!("{hn} {}", e.name)
                    };
                    let label = format_address_label(&name, &comps);
                    if let Some(cp) = ctx_prefix {
                        if !label_matches_ctx_prefix(&label, cp) {
                            continue;
                        }
                    }
                    let loc_pop = enclosing_locality_pop(
                        &s2.macros,
                        locals,
                        e.parent_admins[3],
                        comps.locality.as_deref(),
                    );
                    let loc_boost = if focus_pt.is_none() {
                        loc_pop * 2.6
                    } else {
                        loc_pop * 0.35
                    };
                    let sn_norm = normalize_attribute(&e.name);
                    let st_completeness = if street_prefix.is_empty() {
                        0.0
                    } else {
                        (street_prefix.len() as f64 / sn_norm.len().max(1) as f64).min(1.0)
                    };
                    let verbatim_prefix_b =
                        if !street_prefix.is_empty() && sn_norm.starts_with(street_prefix) {
                            0.75
                        } else {
                            0.0
                        };
                    let vp_tight_b = focus_pt
                        .map(|(fla, flo)| {
                            let d_km = haversine_meters(fla, flo, hit.lat, hit.lon) / 1000.0;
                            1.05 / (1.0 + d_km / 1.8)
                        })
                        .unwrap_or(0.0);
                    let prec_w = if focus_pt.is_some() { 0.24 } else { 0.65 };
                    let score = 4.5
                        + hit.precision_boost * prec_w
                        + st_completeness * 1.4
                        + verbatim_prefix_b
                        + e.popularity()
                        + loc_boost
                        + vp_tight_b
                        + focus_proximity_bias(focus_pt, hit.lat, hit.lon);
                    let highlights = compute_highlights(&label, trimmed);
                    results.push(TxgHit {
                        label,
                        name,
                        lat: hit.lat,
                        lon: hit.lon,
                        layer: layer.to_string(),
                        match_level: match_level.to_string(),
                        confidence: (score / 9.5).clamp(0.35, 0.99),
                        score,
                        shard_id: s2.root.shard_id.clone(),
                        housenumber: comps.housenumber.clone(),
                        apn: hit.apn,
                        postcode: comps.postcode.clone(),
                        highlights,
                        matched_tokens: vec![street_prefix.to_string()],
                        components: Some(comps),
                        ..TxgHit::default()
                    });
                }
            }
            continue;
        }
        let is_3letter_iata_pref = street_prefix.len() == 3
            && street_prefix.bytes().all(|b| b.is_ascii_alphabetic());
        let pref_has_digit = street_prefix.bytes().any(|b| b.is_ascii_digit());
        let sp_is_ascii = street_prefix.is_ascii();
        let mut canon_airport_pts: Vec<(f64, f64)> = Vec::new();
        if is_3letter_iata_pref {
            for h in results.iter() {
                if h.layer == "campus" && name_mentions_airport(&h.name) {
                    canon_airport_pts.push((h.lat, h.lon));
                }
            }
            for e in &s2.ents {
                if e.source == SOURCE_CANONICAL
                    && e.layer == LAYER_CAMPUS
                    && name_mentions_airport(&e.name)
                {
                    canon_airport_pts.push((e.lat, e.lon));
                }
            }
        }
        for e in &s2.ents {
            {
                let en = normalize_attribute(&e.name);
                let is_metro_match = is_macro_admin_layer(e.layer)
                    && texspace_text::metro_code_component_names(street_prefix)
                        .contains(&en.as_str());
                let name_matches_prefix = street_prefix.is_empty()
                    || is_metro_match
                    || ac.prefix_variants.iter().any(|vp| {
                        en.starts_with(vp)
                            || strip_directional_affix(&en)
                                .as_deref()
                                .is_some_and(|nd| nd.starts_with(vp))
                            || strip_romance_street_connectors(&en)
                                .as_deref()
                                .is_some_and(|nr| nr.starts_with(vp))
                            || en
                                .strip_prefix("the ")
                                .or_else(|| en.strip_prefix("la "))
                                .or_else(|| en.strip_prefix("le "))
                                .or_else(|| en.strip_prefix("el "))
                                .is_some_and(|na| na.starts_with(vp))
                    })
                    || (sp_is_ascii
                        && !e.name.is_ascii()
                        && romanize_to_latin_variants(&e.name).iter().any(|r| {
                            let rn = normalize_attribute(r);
                            ac.prefix_variants.iter().any(|vp| rn.starts_with(vp))
                        }));
                // Prevent OSM highway ref tags (e.g. Bulgarian road ref `sfo1042`) from surfacing
                // unrelated streets (`"1-ва"`, `"Букорска"`) on pure-alphabetic typeahead prefixes.
                if e.layer == LAYER_STREET && !pref_has_digit && !name_matches_prefix {
                    continue;
                }
                let (elat, elon) = if e.layer == LAYER_STREET
                    && focus_pt.is_some()
                    && !e.polyline.is_empty()
                {
                    snap_street_to_focus(&[e], focus_pt)
                } else {
                    (e.lat, e.lon)
                };
                let comps = resolve_txg_admin_for_entity(
                    &s2.macros,
                    locals,
                    elat,
                    elon,
                    e.parent_admins,
                    NO_ADMIN,
                );
                let label = format_address_label(&e.name, &comps);
                if let Some(cp) = ctx_prefix {
                    if !label_matches_ctx_prefix(&label, cp) {
                        continue;
                    }
                }
                let completeness = if is_metro_match {
                    1.0
                } else if name_matches_prefix {
                    (street_prefix.len() as f64 / en.len().max(1) as f64).min(1.0)
                } else {
                    0.25
                };
                let mut loc_pop = enclosing_locality_pop(
                    &s2.macros,
                    locals,
                    e.parent_admins[3],
                    comps.locality.as_deref(),
                );
                if e.layer <= LAYER_LOCALITY {
                    loc_pop = loc_pop.max(e.popularity());
                }
                let loc_boost = if focus_pt.is_none() {
                    loc_pop * 1.4
                } else {
                    loc_pop * 0.25
                };
                let (comp_w, pop_w, layer_adj) = if focus_pt.is_none() {
                    let adj = if e.layer == LAYER_STREET && !attr_has_street_suffix(street_prefix) {
                        -0.8
                    } else if e.layer == LAYER_VENUE && e.popularity() <= 0.55 {
                        -0.55
                    } else {
                        0.0
                    };
                    let exact_b = if !is_3letter_iata_pref
                        && street_prefix.len() >= 4
                        && ac.prefix_variants.iter().any(|v| v == &en)
                    {
                        0.65
                    } else {
                        0.0
                    };
                    (0.55, 3.0, adj + exact_b)
                } else {
                    let pref_starts_st = street_prefix
                        .split_whitespace()
                        .next()
                        .is_some_and(is_bare_street_affix);
                    let adj = if e.layer == LAYER_VENUE && e.popularity() <= 0.52 {
                        -0.45
                    } else if e.layer == LAYER_STREET
                        && (pref_starts_st || attr_has_street_suffix(street_prefix))
                    {
                        0.35
                    } else {
                        0.0
                    };
                    let exact_b = if ac.prefix_variants.iter().any(|v| v == &en) {
                        1.0
                    } else {
                        0.0
                    };
                    (2.2, 2.4, adj + exact_b)
                };
                let dup_airport_pen = if is_3letter_iata_pref
                    && e.source != SOURCE_CANONICAL
                    && matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK)
                    && name_mentions_airport(&e.name)
                    && canon_airport_pts.iter().any(|&(cla, clo)| {
                        let d = haversine_meters(elat, elon, cla, clo);
                        d > 1_500.0 && d <= 75_000.0
                    }) {
                    -3.5
                } else {
                    0.0
                };
                let vp_tight_b = focus_pt
                    .map(|(fla, flo)| {
                        let d_km = haversine_meters(fla, flo, elat, elon) / 1000.0;
                        0.85 / (1.0 + d_km / 2.0)
                    })
                    .unwrap_or(0.0);
                let score = 3.8
                    + completeness * comp_w
                    + e.popularity() * pop_w
                    + loc_boost
                    + layer_adj
                    + dup_airport_pen
                    + vp_tight_b
                    + focus_proximity_bias(focus_pt, elat, elon);
                let highlights = compute_highlights(&label, trimmed);
                let (bbox, geometry) = find_admin_bounds(&s2.macros, locals, e);
                results.push(TxgHit {
                    label,
                    name: e.name.clone(),
                    lat: elat,
                    lon: elon,
                    layer: layer_name(e.layer).to_string(),
                    match_level: layer_name(e.layer).to_string(),
                    confidence: (score / 8.5).clamp(0.30, 0.96),
                    score,
                    shard_id: s2.root.shard_id.clone(),
                    postcode: comps.postcode.clone(),
                    highlights,
                    matched_tokens: vec![street_prefix.to_string()],
                    components: Some(comps),
                    bbox,
                    geometry,
                    ..TxgHit::default()
                });
            }
        }
    }
}

#[inline]
fn label_matches_ctx_prefix(label: &str, cp: &str) -> bool {
    let norm_label = normalize_attribute(label);
    norm_label.contains(cp)
        || texspace_text::metro_code_component_names(cp)
            .iter()
            .any(|exp| norm_label.contains(exp))
}

fn shard_prominence(sd: &ShardCatalogEntry) -> f64 {
    let area = ((sd.max_lat - sd.min_lat).abs() * (sd.max_lon - sd.min_lon).abs()).max(0.05);
    ((sd.address_count as f64) + (sd.entity_count as f64) * 4.0) / area.powf(0.25)
}

fn enclosing_locality_pop(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    parent_loc_idx: u32,
    locality: Option<&str>,
) -> f64 {
    if parent_loc_idx != NO_ADMIN {
        if let Some(a) = macros.get(parent_loc_idx as usize) {
            return a.popularity();
        }
    }
    let Some(loc) = locality else {
        return 0.0;
    };
    locals
        .iter()
        .filter(|a| a.layer == LAYER_LOCALITY && a.name.eq_ignore_ascii_case(loc))
        .map(|a| a.popularity())
        .fold(0.0f64, f64::max)
}

fn is_admin_layer_name(layer: &str) -> bool {
    matches!(
        layer,
        "country" | "region" | "county" | "locality" | "macrohood" | "neighbourhood" | "microhood"
    )
}

fn dedupe_txg_hits(results: Vec<TxgHit>, limit: usize) -> Vec<TxgHit> {
    let mut deduped: Vec<TxgHit> = Vec::with_capacity(limit);
    let mut deduped_norms: Vec<String> = Vec::with_capacity(limit);
    for cand in results {
        let cand_norm = normalize_attribute(&cand.name);
        let cand_admin = is_admin_layer_name(&cand.layer);
        let is_dup = deduped.iter().zip(deduped_norms.iter()).any(|(e, e_norm)| {
            let d = haversine_meters(e.lat, e.lon, cand.lat, cand.lon);
            let same_class = is_admin_layer_name(&e.layer) == cand_admin;
            (d < 250.0 && e.label.eq_ignore_ascii_case(&cand.label))
                || (d < 300.0
                    && same_class
                    && !cand_norm.is_empty()
                    && (e_norm == &cand_norm
                        || strsim::jaro_winkler(e_norm, &cand_norm) >= 0.85))
        });
        if !is_dup {
            deduped.push(cand);
            deduped_norms.push(cand_norm);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}

fn split_street_and_ctx(rest: &[String]) -> (String, Option<String>) {
    for (i, tok) in rest.iter().enumerate() {
        if i >= 1 && is_bare_street_affix(tok) && !matches!(tok.as_str(), "n" | "s" | "e" | "w") {
            let st = normalize_attribute(&rest[..=i].join(" "));
            let ctx = if i + 1 < rest.len() {
                Some(normalize_attribute(&rest[i + 1..].join(" ")))
            } else {
                None
            };
            return (st, ctx);
        }
    }
    (normalize_attribute(&rest.join(" ")), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_preserves_locality_alongside_nearby_namesake_poi() {
        let poi = TxgHit {
            label: "SAINT-LOUIS-DU-HA-HA BP, Saint-Louis-du-Ha! Ha!, G0L3S0, Québec".into(),
            name: "SAINT-LOUIS-DU-HA-HA BP".into(),
            lat: 47.67065,
            lon: -68.97653,
            layer: "landmark".into(),
            match_level: "landmark".into(),
            score: 6.5,
            ..TxgHit::default()
        };
        let village = TxgHit {
            label: "Saint-Louis-du-Ha! Ha!, Québec".into(),
            name: "Saint-Louis-du-Ha! Ha!".into(),
            lat: 47.67094,
            lon: -68.97972,
            layer: "locality".into(),
            match_level: "locality".into(),
            score: 7.1,
            ..TxgHit::default()
        };
        let dup_village = TxgHit {
            label: "Saint-Louis-du-Ha! Ha!, Canada".into(),
            name: "Saint-Louis-du-Ha! Ha!".into(),
            lat: 47.67094,
            lon: -68.97972,
            layer: "locality".into(),
            match_level: "locality".into(),
            score: 7.0,
            ..TxgHit::default()
        };
        let out = dedupe_txg_hits(vec![village, dup_village, poi], 5);
        assert_eq!(out.len(), 2, "duplicate locality collapses, nearby POI stays separate: {:?}", out);
        assert_eq!(out[0].layer, "locality");
        assert_eq!(out[1].layer, "landmark");
    }
}
