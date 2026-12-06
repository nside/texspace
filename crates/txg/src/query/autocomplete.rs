//! Sans-I/O typeahead autocomplete (`step_autocomplete`) with highlight ranges.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{Footprint, cover_point, haversine_meters, parse_direct_location};
use texspace_text::{
    compute_highlights, expand_autocomplete_prefix_variants, is_bare_street_affix,
    normalize_attribute, normalize_housenumber, romanize_to_latin_variants,
    split_comma_admin_prefix, strip_directional_affix, strip_romance_street_connectors, tokenize,
};

use super::admin::*;
use super::cache::TxgCache;
use super::house::{
    block_overlaps_ranges, cell_overlaps_ranges, footprint_to_ranges, resolve_house_on_street,
};
use super::rank::{focus_proximity_bias, unpack_house_hit};
use super::router::pick_shard_for_point;
use super::types::*;
use crate::codec::{NO_ADMIN, hn_sort_key, s2_cell_l30};
use crate::format::*;
use crate::overlay::collect_overlay_search_hits;
use crate::v3::PoiFence;

pub fn step_autocomplete(
    target: &TxgTarget,
    cache: &mut TxgCache,
    prefix: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let trimmed = prefix.trim();
    // Fast-path: direct coordinates, S2/H3 cells, Slippy tiles, quadkeys, geohashes, Plus Codes,
    // DMS/DDM, WKT, `geo:` URIs, and map URLs resolve in 0 Range requests right inside typeahead!
    if let Some(loc) = parse_direct_location(trimmed) {
        let geometry = loc
            .polygon
            .as_ref()
            .map(|ring| serde_json::json!({ "type": "Polygon", "coordinates": [ring] }));
        let hit = TxgHit {
            label: loc.label,
            name: trimmed.to_string(),
            lat: loc.lat,
            lon: loc.lon,
            layer: loc.kind.to_string(),
            match_level: loc.kind.to_string(),
            confidence: 0.99,
            score: 12.0,
            shard_id: "direct".to_string(),
            housenumber: None,
            unit: None,
            apn: None,
            postcode: None,
            highlights: Vec::new(),
            matched_tokens: vec![trimmed.to_string()],
            conflicting_tokens: Vec::new(),
            components: None,
            bbox: loc.bbox,
            polygon: loc.polygon,
            geometry,
            zoom: loc.zoom,
            properties: None,
        };
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 1,
            results: vec![hit],
            range_stats: cache.take_query_stats(),
        }));
    }
    let tokens = tokenize(trimmed);
    if tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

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

    // Case 1: Global place prefix in routed mode (no leading house number -> 1 RTT via router admin blocks!).
    // When `focus_pt` is set, do NOT early-return if router hits are far from the viewport; instead
    // collect them and merge with focused-shard local streets/POIs/airports in Case 2!
    let mut router_admin_results: Vec<TxgHit> = Vec::new();
    if leading_hn.is_none() {
        if let TxgTarget::Routed { router_path } = target {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let (norm_pref, admin_ctx_opt) = match &comma_admin {
                Some((p, a)) => (p.clone(), Some(a.as_str())),
                None => (normalize_attribute(trimmed), None),
            };
            let fences = router.find_admin_prefix_blocks(&norm_pref, 2);
            let mut admin_hits: Vec<RouterAdminRow> = Vec::new();
            for f in fences {
                if let Some(rows) = cache.get_router_admin_block(
                    router_path,
                    router.compression,
                    f.block,
                    &mut missing,
                )? {
                    for r in rows.iter() {
                        if r.name_norm.starts_with(&norm_pref) {
                            admin_hits.push(r.clone());
                        }
                    }
                }
            }
            // If comma-qualified (`"Siracusa, It"`, `"Paris, Texas"`), also fetch admin blocks for
            // the trailing region/country prefix so we match the right shard!
            let mut ctx_shard_mask = 0u128;
            let mut ctx_admin_rows: Vec<RouterAdminRow> = Vec::new();
            if let Some(actx) = admin_ctx_opt {
                for f in router.find_admin_prefix_blocks(actx, 2) {
                    if let Some(rows) = cache.get_router_admin_block(
                        router_path,
                        router.compression,
                        f.block,
                        &mut missing,
                    )? {
                        for r in rows.iter() {
                            if r.name_norm.starts_with(actx) {
                                ctx_shard_mask |= 1u128 << (r.shard_idx as u32).min(127);
                                ctx_admin_rows.push(r.clone());
                            }
                        }
                    }
                }
            }
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            if !admin_hits.is_empty() {
                let mut results: Vec<TxgHit> = admin_hits
                    .into_iter()
                    .filter_map(|r| {
                        let shard_bit = 1u128 << (r.shard_idx as u32).min(127);
                        let mut ctx_bonus = 0.0;
                        let mut label = r.display_name.clone();
                        if let Some(actx) = admin_ctx_opt {
                            let same_shard = (ctx_shard_mask & shard_bit) != 0;
                            let name_has = r.name_norm.contains(actx);
                            if !same_shard && !name_has {
                                return None;
                            }
                            ctx_bonus = 2.5;
                            // Enrich display label with matching region/country name when available.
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
                        let completeness =
                            (norm_pref.len() as f64 / r.name_norm.len().max(1) as f64).min(1.0);
                        let score = 3.6
                            + completeness * 1.0
                            + pop * 3.0
                            + ctx_bonus
                            + focus_proximity_bias(focus_pt, r.lat, r.lon);
                        let shard_id = router
                            .shards
                            .get(r.shard_idx as usize)
                            .map(|s| s.shard_id.clone())
                            .unwrap_or_default();
                        let hl = compute_highlights(&label, trimmed);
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
                            housenumber: None,
                            unit: None,
                            apn: None,
                            postcode: None,
                            highlights: hl,
                            matched_tokens: vec![norm_pref.clone()],
                            conflicting_tokens: Vec::new(),
                            components: None,
                            bbox: None,
                            polygon: None,
                            geometry: None,
                            zoom: None,
                            properties: None,
                        })
                    })
                    .collect();
                results.sort_by(|a, b| b.score.total_cmp(&a.score));
                let deduped = dedupe_txg_hits(results, limit);
                let early_return = if comma_admin.is_some() {
                    !deduped.is_empty()
                } else if let Some((fla, flo)) = focus_pt {
                    // Only early-return when focused if we already have >= limit nearby admin hits!
                    deduped.len() >= limit
                        && deduped
                            .iter()
                            .all(|h| haversine_meters(fla, flo, h.lat, h.lon) <= 30_000.0)
                } else {
                    // Unfocused: only short-circuit when high-prominence global admins fill the list
                    // so a single obscure village never blocks major landmarks, airports, or streets!
                    deduped.len() >= limit
                        && deduped[0].score >= 6.8
                        && deduped.iter().take(limit).all(|h| h.score >= 5.6)
                };
                if early_return {
                    let mut final_hits = deduped;
                    final_hits.extend(overlay_hits);
                    final_hits.sort_by(|a, b| b.score.total_cmp(&a.score));
                    let final_hits = dedupe_txg_hits(final_hits, limit);
                    return Ok(Step::Done(TxgSearchResponse {
                        query: prefix.to_string(),
                        count: final_hits.len(),
                        results: final_hits,
                        range_stats: cache.take_query_stats(),
                    }));
                }
                router_admin_results = deduped;
            }
        }
    }

    // Case 2: Street/address/POI prefix inside focused or top-prominence routed shard(s)!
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
        let mut final_hits = router_admin_results;
        final_hits.extend(overlay_hits);
        final_hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        final_hits.truncate(limit);
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: final_hits.len(),
            results: final_hits,
            range_stats: cache.take_query_stats(),
        }));
    }

    // Fix 1-char street prefix (`"60 L"`, `"14 C"`): previously `prefix_variants` was empty for
    // `len == 1`, causing 7/19 focused 4-char autocomplete cases to return EMPTY_RESULTS!
    let prefix_variants = if street_prefix.len() >= 2 {
        expand_autocomplete_prefix_variants(&street_prefix)
    } else if !street_prefix.is_empty() {
        vec![street_prefix.clone()]
    } else {
        Vec::new()
    };

    let mut derived_focus_pt = focus_pt;
    let target_shards: Vec<(String, Option<u32>)> = match target {
        TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            if let Some((fla, flo)) = focus_pt {
                if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                    vec![(sd.rel_path.clone(), Some(sd.shard_root_end))]
                } else {
                    Vec::new()
                }
            } else {
                // Unfocused global typeahead: union shard bitmasks across all prefix variants AND
                // accumulate TXR3 inline `top_shards` / exact-prefix specificity so unique global
                // landmarks/airports/streets outside the top-6 densest US/EU shards still route cleanly!
                let mut bm = crate::v3::ShardSet::default();
                let mut shard_match_score: HashMap<usize, f64> = HashMap::new();
                let mut seen_router_blocks: HashSet<u64> = HashSet::new();
                for vp in &prefix_variants {
                    for f in find_str_prefix_fences(&router.attr_fences, vp, 2) {
                        if !seen_router_blocks.insert(f.block.offset) {
                            continue;
                        }
                        if let Some(rows) = cache.get_router_attr_block(
                            router_path,
                            router.compression,
                            f.block,
                            &mut missing,
                        )? {
                            for r in rows.iter() {
                                if prefix_variants.iter().any(|p| r.attr_norm.starts_with(p)) {
                                    bm.union_with(&r.shard_set);
                                    let scnt = r.shard_set.len().max(1) as f64;
                                    let exact_b = if prefix_variants.contains(&r.attr_norm) {
                                        2.2
                                    } else {
                                        1.0 / (1.0 + (r.attr_norm.len().saturating_sub(street_prefix.len())) as f64 * 0.15)
                                    };
                                    if scnt <= 12.0 {
                                        for sid in r.shard_set.iter() {
                                            *shard_match_score.entry(sid as usize).or_insert(0.0) +=
                                                exact_b / scnt.sqrt();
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
                }
                let mut admin_matches: Vec<RouterAdminRow> = Vec::new();
                if let Some(ref ctx) = ctx_prefix {
                    if ctx.len() >= 2 {
                        for f in router.find_admin_prefix_blocks(ctx, 2) {
                            if let Some(rows) = cache.get_router_admin_block(
                                router_path,
                                router.compression,
                                f.block,
                                &mut missing,
                            )? {
                                for r in rows.iter() {
                                    if r.name_norm.starts_with(ctx.as_str()) {
                                        admin_matches.push(r.clone());
                                    }
                                }
                            }
                        }
                    }
                }
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
                let mut chosen: Vec<usize> = Vec::new();
                if !admin_matches.is_empty() {
                    admin_matches.sort_by(|a, b| {
                        let a_in = bm.is_empty() || bm.contains(a.shard_idx);
                        let b_in = bm.is_empty() || bm.contains(b.shard_idx);
                        b_in.cmp(&a_in)
                            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
                            .then_with(|| a.name_norm.len().cmp(&b.name_norm.len()))
                    });
                    let best = &admin_matches[0];
                    derived_focus_pt = Some((best.lat, best.lon));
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
                    cand_idxs.truncate(6);
                    chosen = cand_idxs;
                } else if !router.shards.is_empty() {
                    chosen.push(0);
                }
                chosen
                    .into_iter()
                    .filter_map(|idx| router.shards.get(idx))
                    .map(|sd| (sd.rel_path.clone(), Some(sd.shard_root_end)))
                    .collect()
            }
        }
    };
    let focus_pt = derived_focus_pt;

    if target_shards.is_empty() {
        let mut final_hits = router_admin_results;
        final_hits.extend(overlay_hits);
        final_hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let final_hits = dedupe_txg_hits(final_hits, limit);
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: final_hits.len(),
            results: final_hits,
            range_stats: cache.take_query_stats(),
        }));
    }

    // Stage 2A: Load shard roots for all target shards in one batch.
    let mut loaded_roots: Vec<(String, std::sync::Arc<ShardRoot>)> =
        Vec::with_capacity(target_shards.len());
    for (sp, hint) in &target_shards {
        if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
            loaded_roots.push((sp.clone(), root));
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 30_000.0, 12));
    let pref_nodir = strip_directional_affix(&street_prefix);

    // Stage 2B: Fetch ATTR prefix blocks + ADMIN_MACRO + viewport-local ENTS across target shards.
    struct ShardStage1 {
        shard_path: String,
        root: std::sync::Arc<ShardRoot>,
        matching_attrs: Vec<AttrRow>,
        used_fallback: bool,
        macros: std::sync::Arc<Vec<TxgAdmin>>,
        viewport_ents: Vec<TxgEntity>,
    }

    let mut stage1: Vec<ShardStage1> = Vec::with_capacity(loaded_roots.len());
    for (shard_path, root) in loaded_roots {
        let mut seen_attr_blocks: HashSet<u64> = HashSet::new();
        let mut matching_attrs: Vec<AttrRow> = Vec::new();
        let mut fallback_attrs: Vec<AttrRow> = Vec::new();
        for vp in &prefix_variants {
            for f in find_str_prefix_fences(&root.attr_fences, vp, 4) {
                if !seen_attr_blocks.insert(f.block.offset) {
                    continue;
                }
                if let Some(rows) =
                    cache.get_shard_attr_block(&shard_path, root.compression, f.block, &mut missing)?
                {
                    for r in rows.iter() {
                        if prefix_variants.iter().any(|p| r.norm.starts_with(p)) {
                            if let Some(ref ffp) = focus_fp {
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
        matching_attrs.sort_by(|a, b| {
            a.norm
                .len()
                .cmp(&b.norm.len())
                .then_with(|| b.entity_count.cmp(&a.entity_count))
        });
        matching_attrs.truncate(16);

        let macros = if root.version >= 3 && !root.admin_names_block.is_empty() {
            cache
                .get_shard_admin_names(
                    &shard_path,
                    root.compression,
                    root.admin_names_block,
                    &mut missing,
                )?
                .unwrap_or_default()
        } else {
            cache
                .get_shard_admin_block(
                    &shard_path,
                    root.compression,
                    root.macro_admin_block,
                    &mut missing,
                )?
                .unwrap_or_default()
        };

        // Fast viewport-local Hilbert `ENTS` + TXS3 `POIS` scan whenever `focus_pt` is set!
        // Always probe exact `s2_cell_l30(fla, flo)` + tight core FIRST so Hilbert ordering never
        // starves nearby streets/POIs in dense metros, and scan dedicated `POIS` blocks up to 8 km!
        let mut viewport_ents: Vec<TxgEntity> = Vec::new();
        if let Some((fla, flo)) = focus_pt {
            let p_cell = s2_cell_l30(fla, flo);
            let vp_radius_m = if leading_hn.is_some() { 3_000.0 } else { 4_000.0 };
            let mut vp_fences: Vec<EntFence> = Vec::new();
            let mut push_vp = |ef: EntFence| {
                if vp_fences.len() < 20
                    && !vp_fences.iter().any(|x| x.block.offset == ef.block.offset)
                {
                    vp_fences.push(ef);
                }
            };
            for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
                push_vp(ef);
            }
            for &(rad_m, max_cells) in &[(1_500.0_f64, 6usize), (vp_radius_m, 8)] {
                let vp_cap = cover_point(fla, flo, rad_m, max_cells);
                for &c in vp_cap.cells() {
                    let cid = CellId(c);
                    for ef in
                        root.find_ent_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 4)
                    {
                        push_vp(ef);
                    }
                }
            }
            let mut vp_poi_fences: Vec<PoiFence> = Vec::new();
            if leading_hn.is_none() && !root.poi_fences.is_empty() {
                let mut push_pf = |pf: PoiFence| {
                    if vp_poi_fences.len() < 12
                        && !vp_poi_fences.iter().any(|x| x.block.offset == pf.block.offset)
                    {
                        vp_poi_fences.push(pf);
                    }
                };
                for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
                    push_pf(pf);
                }
                for &(rad_m, max_cells) in &[(2_000.0_f64, 6usize), (8_000.0, 8)] {
                    let cap = cover_point(fla, flo, rad_m, max_cells);
                    for &c in cap.cells() {
                        let cid = CellId(c);
                        for pf in root.find_poi_blocks_for_s2_range(
                            cid.range_min().0,
                            cid.range_max().0,
                            4,
                        ) {
                            push_pf(pf);
                        }
                    }
                }
            }
            let sp_is_ascii = street_prefix.is_ascii();
            let matches_vp_entity = |e: &TxgEntity, max_r: f64| -> bool {
                if leading_hn.is_some() {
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
                }) || pref_nodir.as_deref().is_some_and(|np| {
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
            let mut seen_vp_hids: HashSet<u32> = HashSet::new();
            for ef in vp_fences {
                if let Some(rows) =
                    cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
                {
                    for e in rows.iter() {
                        if matches_vp_entity(e, vp_radius_m + 800.0)
                            && seen_vp_hids.insert(e.hilbert_id)
                        {
                            viewport_ents.push(e.clone());
                        }
                    }
                }
            }
            for pf in vp_poi_fences {
                if let Some(rows) =
                    cache.get_shard_poi_block(&shard_path, root.compression, pf, &mut missing)?
                {
                    for e in rows.iter() {
                        if matches_vp_entity(e, 8_500.0) && seen_vp_hids.insert(e.hilbert_id) {
                            viewport_ents.push(e.clone());
                        }
                    }
                }
            }
        }

        stage1.push(ShardStage1 {
            shard_path,
            root,
            matching_attrs,
            used_fallback,
            macros,
            viewport_ents,
        });
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2C: Collect postings -> ENTS blocks across all target shards.
    struct ShardStage2 {
        shard_path: String,
        root: std::sync::Arc<ShardRoot>,
        macros: std::sync::Arc<Vec<TxgAdmin>>,
        ents: Vec<TxgEntity>,
    }
    let inner_focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 5_000.0, 8));
    let mut stage2_hids: Vec<(ShardStage1, Vec<u32>)> = Vec::with_capacity(stage1.len());
    for s1 in stage1 {
        let local_focus_ranges = if s1.used_fallback {
            None
        } else {
            inner_focus_fp.as_ref().map(footprint_to_ranges)
        };
        let focus_ranges = if s1.used_fallback {
            None
        } else {
            focus_fp.as_ref().map(footprint_to_ranges)
        };
        // Preserve local-first insertion order so `.truncate(48)` NEVER drops high-Hilbert-ID
        // focused entities behind low-Hilbert-ID entities elsewhere in the shard!
        let mut cand_hids: Vec<u32> = Vec::new();
        let mut seen_cands: HashSet<u32> = HashSet::new();
        let push_cand = |hid: u32, ord: &mut Vec<u32>, seen: &mut HashSet<u32>| {
            if seen.insert(hid) {
                ord.push(hid);
            }
        };
        let range_tiers: Vec<Option<&[(u64, u64)]>> = match (local_focus_ranges.as_deref(), focus_ranges.as_deref()) {
            (Some(lr), Some(fr)) => vec![Some(lr), Some(fr)],
            (None, Some(fr)) => vec![Some(fr)],
            _ => vec![None],
        };
        for a in &s1.matching_attrs {
            match &a.postings {
                AttrPostings::Inline(pairs) => {
                    for tier in &range_tiers {
                        for &(c, hid) in pairs {
                            if tier.is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                                push_cand(hid, &mut cand_hids, &mut seen_cands);
                            }
                        }
                    }
                }
                AttrPostings::Spilled {
                    first_block,
                    block_count,
                } => {
                    let start = *first_block as usize;
                    let end = (start + *block_count as usize).min(s1.root.post_blocks.len());
                    for tier in &range_tiers {
                        let mut chunks = 0usize;
                        for pb in &s1.root.post_blocks[start..end] {
                            if let Some(fr) = tier {
                                if !block_overlaps_ranges(pb.first_s2_cell, pb.last_s2_cell, fr) {
                                    continue;
                                }
                            }
                            chunks += 1;
                            if chunks > 4 {
                                break;
                            }
                            if let Some(pairs) = cache.get_shard_post_block(
                                &s1.shard_path,
                                s1.root.compression,
                                pb.block,
                                &mut missing,
                            )? {
                                for &(c, hid) in pairs.iter() {
                                    if tier.is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                                        push_cand(hid, &mut cand_hids, &mut seen_cands);
                                        if cand_hids.len() >= 64 {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        if cand_hids.len() >= 24 {
                            break;
                        }
                    }
                }
                AttrPostings::SpilledPages(pages) => {
                    for tier in &range_tiers {
                        let mut chunks = 0usize;
                        for p in pages {
                            if let Some(fr) = tier {
                                if !block_overlaps_ranges(p.first_s2_cell, p.last_s2_cell, fr) {
                                    continue;
                                }
                            }
                            chunks += 1;
                            if chunks > 4 {
                                break;
                            }
                            if let Some(lists) = cache.get_shard_post_page(
                                &s1.shard_path,
                                s1.root.compression,
                                p.page,
                                &mut missing,
                            )? {
                                if let Some(pairs) = lists.get(p.sub_idx as usize) {
                                    for &(c, hid) in pairs {
                                        if tier.is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                                            push_cand(hid, &mut cand_hids, &mut seen_cands);
                                            if cand_hids.len() >= 64 {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if cand_hids.len() >= 24 {
                            break;
                        }
                    }
                }
            }
        }
        cand_hids.truncate(48);
        cand_hids.sort_unstable();
        stage2_hids.push((s1, cand_hids));
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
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
                        &mut missing,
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
        ents.sort_by(|a, b| {
            let sa = a.popularity() + focus_proximity_bias(focus_pt, a.lat, a.lon);
            let sb = b.popularity() + focus_proximity_bias(focus_pt, b.lat, b.lon);
            sb.total_cmp(&sa)
        });
        let cap = if leading_hn.is_some() && street_prefix.len() < 2 {
            64
        } else if focus_pt.is_none() {
            12
        } else {
            24
        };
        ents.truncate(cap);
        stage2.push(ShardStage2 {
            shard_path: s1.shard_path,
            root: s1.root,
            macros: s1.macros,
            ents,
        });
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2D: Fetch ADDR blocks + local ADMIN blocks across all target shards.
    type ShardStage3 = (ShardStage2, HashMap<u32, Vec<TxgAddr>>, Vec<TxgAdmin>);
    let hn_key_opt = leading_hn.as_deref().map(hn_sort_key);
    let mut stage3: Vec<ShardStage3> = Vec::with_capacity(stage2.len());
    for s2 in stage2 {
        let mut addr_map: HashMap<u32, Vec<TxgAddr>> = HashMap::new();
        let mut locals: Vec<TxgAdmin> = Vec::new();
        let mut seen_admin_blocks: HashSet<u64> = HashSet::new();

        for e in &s2.ents {
            if let (Some(_), true) = (
                &leading_hn,
                e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0),
            ) {
                let mut rows_out = Vec::new();
                for af in s2.root.find_addr_blocks(e.hilbert_id, hn_key_opt, 2) {
                    if let Some(rows) = cache.get_shard_addr_block(
                        &s2.shard_path,
                        s2.root.compression,
                        af.block,
                        &mut missing,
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
                for af in
                    s2.root
                        .find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1)
                {
                    if seen_admin_blocks.len() < 6 && seen_admin_blocks.insert(af.block.offset) {
                        if let Some(rows) = cache.get_shard_admin_block(
                            &s2.shard_path,
                            s2.root.compression,
                            af.block,
                            &mut missing,
                        )? {
                            locals.extend(rows.iter().cloned());
                        }
                    }
                }
            }
        }
        stage3.push((s2, addr_map, locals));
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 2E: Score & fuse results across all probed shards + router admin hits + overlays.
    let mut results: Vec<TxgHit> = router_admin_results;
    for (s2, addr_map, locals) in &stage3 {
        for e in &s2.ents {
            if let Some(ref hn) = leading_hn {
                if e.layer != LAYER_STREET {
                    continue;
                }
                let addrs = addr_map.get(&e.hilbert_id).map(|v| v.as_slice()).unwrap_or(&[]);
                let Some(raw_hit) = resolve_house_on_street(e, hn, addrs) else {
                    continue;
                };
                // For ultra-short prefixes (0–1 street chars), require an exact rooftop/parcel match.
                if street_prefix.len() < 2
                    && !matches!(
                        raw_hit,
                        super::house::HouseHit::Parcel(_) | super::house::HouseHit::Rooftop(_)
                    )
                {
                    continue;
                }
                let hit = unpack_house_hit(Some(raw_hit), &[e], None, None, false, true);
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
                comps.housenumber = Some(hn.clone());
                comps.street = Some(e.name.clone());
                let name = format!("{hn} {}", e.name);
                let label = format_address_label(&name, &comps);
                if let Some(ref cp) = ctx_prefix {
                    if !normalize_attribute(&label).contains(cp) {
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
                let score = 4.5
                    + hit.precision_boost * 0.65
                    + e.popularity()
                    + loc_boost
                    + focus_proximity_bias(focus_pt, hit.lat, hit.lon);
                let hl = compute_highlights(&label, trimmed);
                results.push(TxgHit {
                    label,
                    name,
                    lat: hit.lat,
                    lon: hit.lon,
                    layer: hit.layer.to_string(),
                    match_level: hit.match_level.to_string(),
                    confidence: (score / 9.5).clamp(0.35, 0.99),
                    score,
                    shard_id: s2.root.shard_id.clone(),
                    housenumber: Some(hn.clone()),
                    unit: None,
                    apn: hit.apn,
                    postcode: comps.postcode.clone(),
                    highlights: hl,
                    matched_tokens: vec![street_prefix.clone()],
                    conflicting_tokens: Vec::new(),
                    components: Some(comps),
                    bbox: None,
                    polygon: None,
                    geometry: None,
                    zoom: None,
                    properties: None,
                });
            } else {
                let comps = resolve_txg_admin_for_entity(
                    &s2.macros,
                    locals,
                    e.lat,
                    e.lon,
                    e.parent_admins,
                    NO_ADMIN,
                );
                let label = format_address_label(&e.name, &comps);
                if let Some(ref cp) = ctx_prefix {
                    if !normalize_attribute(&label).contains(cp) {
                        continue;
                    }
                }
                let en = normalize_attribute(&e.name);
                let completeness =
                    (street_prefix.len() as f64 / en.len().max(1) as f64).min(1.0);
                let loc_pop = enclosing_locality_pop(
                    &s2.macros,
                    locals,
                    e.parent_admins[3],
                    comps.locality.as_deref(),
                );
                let loc_boost = if focus_pt.is_none() {
                    loc_pop * 1.4
                } else {
                    loc_pop * 0.25
                };
                let score = 3.8
                    + completeness * 1.6
                    + e.popularity() * 2.0
                    + loc_boost
                    + focus_proximity_bias(focus_pt, e.lat, e.lon);
                let hl = compute_highlights(&label, trimmed);
                let (bbox, geometry) = find_admin_bounds(&s2.macros, locals, e);
                results.push(TxgHit {
                    label,
                    name: e.name.clone(),
                    lat: e.lat,
                    lon: e.lon,
                    layer: layer_name(e.layer).to_string(),
                    match_level: layer_name(e.layer).to_string(),
                    confidence: (score / 8.5).clamp(0.30, 0.96),
                    score,
                    shard_id: s2.root.shard_id.clone(),
                    housenumber: None,
                    unit: None,
                    apn: None,
                    postcode: comps.postcode.clone(),
                    highlights: hl,
                    matched_tokens: vec![street_prefix.clone()],
                    conflicting_tokens: Vec::new(),
                    components: Some(comps),
                    bbox,
                    polygon: None,
                    geometry,
                    zoom: None,
                    properties: None,
                });
            }
        }
    }

    results.extend(overlay_hits);
    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    let deduped = dedupe_txg_hits(results, limit);

    Ok(Step::Done(TxgSearchResponse {
        query: prefix.to_string(),
        count: deduped.len(),
        results: deduped,
        range_stats: cache.take_query_stats(),
    }))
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

fn dedupe_txg_hits(results: Vec<TxgHit>, limit: usize) -> Vec<TxgHit> {
    let mut deduped: Vec<TxgHit> = Vec::with_capacity(limit);
    let mut deduped_norms: Vec<String> = Vec::with_capacity(limit);
    for cand in results {
        let cand_norm = normalize_attribute(&cand.name);
        let is_dup = deduped.iter().zip(deduped_norms.iter()).any(|(e, e_norm)| {
            let d = haversine_meters(e.lat, e.lon, cand.lat, cand.lon);
            (d < 250.0 && e.label.eq_ignore_ascii_case(&cand.label))
                || (d < 300.0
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
