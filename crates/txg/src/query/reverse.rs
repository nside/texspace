//! Sans-I/O reverse geocoding (`step_reverse`) over TXG shards.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use texspace_spatial::{cover_point, haversine_meters};

use super::admin::*;
use super::cache::TxgCache;
use super::helpers::{collect_s2_fences_for_cells, push_unique_fence};
use super::router::pick_shards_for_point;
use super::types::*;
use crate::codec::{NO_ADMIN, s2_cell_l30};
use crate::format::*;
use crate::overlay::collect_overlay_reverse_hits;
use crate::v4::{PoiFence, RgeoAddr, RgeoFence, RgeoStreet};

type RankedRevHit = (u8, f64, TxgReverseHit);

struct ReverseShardCtx {
    nearby_ents: Vec<TxgEntity>,
    macros: Arc<Vec<TxgAdmin>>,
    locals: Vec<TxgAdmin>,
}

struct RgeoOutcome {
    used_rgeo: bool,
    best_dist_m: f64,
    missing_postcode: bool,
    missing_locality: bool,
    cand_range: Option<(usize, usize)>,
    early_exit: bool,
}

struct AddrHitSpec<'a> {
    dist_m: f64,
    lat: f64,
    lon: f64,
    housenumber: &'a str,
    street_name: &'a str,
    postcode: &'a str,
    apn: &'a str,
    is_parcel: bool,
    parent_admins: [u32; 5],
    locality_override: u32,
}

#[derive(Clone, Copy)]
struct ReverseProbe<'a> {
    shard_path: &'a str,
    root: &'a ShardRoot,
    lat: f64,
    lon: f64,
    p_cell: u64,
    limit: usize,
}

pub fn step_reverse(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    limit: usize,
) -> Result<Step<TxgReverseResponse>> {
    let limit = if limit == 0 { 5 } else { limit };
    let mut missing: Vec<RangeReq> = Vec::new();
    let overlay_rev = collect_overlay_reverse_hits(cache, lat, lon, 150.0, &mut missing)?;

    // Stage 1: Pick covering shard(s) from router catalog (0 extra RTTs once router root cached!).
    let shard_cands: Vec<(String, Option<u32>)> = match target {
        TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let picked = pick_shards_for_point(&router.shards, lat, lon, 3);
            if picked.is_empty() {
                return Ok(Step::Done(TxgReverseResponse {
                    lat,
                    lon,
                    count: 0,
                    results: Vec::new(),
                    range_stats: cache.take_query_stats(),
                }));
            }
            picked
                .into_iter()
                .map(|sd| (sd.rel_path.clone(), Some(sd.shard_root_end)))
                .collect()
        }
    };

    let multi_shard_overlap = shard_cands.len() > 1;
    let p_cell = s2_cell_l30(lat, lon);
    let mut fallback_admin_hit: Option<RankedRevHit> = None;
    let mut candidates: Vec<RankedRevHit> = overlay_rev;

    for (shard_path, root_hint) in shard_cands {
        // Stage 2: Load shard root (on TXS4, `0..shard_root_end` ALSO decodes `ADMIN_NAMES`!).
        let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
            return Ok(Step::NeedRanges(missing));
        };
        let shard_cand_start = candidates.len();

        let probe = ReverseProbe {
            shard_path: &shard_path,
            root: &root,
            lat,
            lon,
            p_cell,
            limit,
        };

        // TXS4 1-RTT Hilbert `RGEO` spatial reverse fast path.
        let rgeo = probe_shard_rgeo(
            &probe,
            multi_shard_overlap,
            cache,
            &mut candidates,
            &mut missing,
        )?;
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }
        if rgeo.early_exit {
            break;
        }

        // Stage 3: Fetch ENTS / POIS / local ADMIN blocks around `(lat, lon)` in 1 parallel RTT.
        let poi_only_fast_path =
            rgeo.used_rgeo && rgeo.best_dist_m <= 30.0 && !root.poi_fences.is_empty();
        let shard_ctx = load_shard_reverse_context(
            &probe,
            poi_only_fast_path,
            rgeo.missing_postcode || rgeo.missing_locality,
            cache,
            &mut missing,
        )?;
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }

        // Backfill missing locality / postcode on Stage 2 RGEO hits using local ADMIN / MACRO_POLY.
        if let Some((r_start, r_end)) = rgeo.cand_range {
            if r_end > r_start && (rgeo.missing_locality || rgeo.missing_postcode) {
                backfill_rgeo_components(
                    &probe,
                    &shard_ctx.locals,
                    &mut candidates[r_start..r_end],
                    cache,
                    &mut missing,
                )?;
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
            }
        }

        // Rank closest streets (projecting onto street polylines for exact road coords).
        let mut streets: Vec<(&TxgEntity, f64, f64, f64)> = shard_ctx
            .nearby_ents
            .iter()
            .filter(|e| e.layer == LAYER_STREET)
            .map(|e| {
                let (pla, plo, d) = entity_closest_point_and_dist_m(lat, lon, e);
                (e, d, pla, plo)
            })
            .filter(|&(_, d, _, _)| d <= 1_500.0)
            .collect();
        streets.sort_by(|a, b| a.1.total_cmp(&b.1));
        streets.truncate(20);

        // Stage 4: Fetch ADDR blocks for the closest streets when RGEO had no rooftop `<= 30 m`.
        if !rgeo.used_rgeo || rgeo.best_dist_m > 30.0 {
            load_and_emit_street_addrs(
                &probe,
                &shard_ctx,
                &streets,
                cache,
                &mut candidates,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
        }

        // Emit nearby POIs (`<= 250 m`) and closest street fallbacks.
        emit_nearby_pois_and_streets(&probe, &shard_ctx, &streets, &mut candidates);

        let shard_best = candidates[shard_cand_start..]
            .iter()
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let shard_has_region = shard_best.is_some_and(|c| c.2.components.region.is_some());
        let cached_router = cache.any_cached_router();
        let router_shards = cached_router.as_deref().map(|r| r.shards.as_slice());
        for (_, _, hit) in &mut candidates[shard_cand_start..] {
            if backfill_unambiguous_shard_country(
                &mut hit.components,
                &probe.root.shard_id,
                &shard_ctx.macros,
                router_shards,
                hit.lat,
                hit.lon,
            ) {
                hit.label = format_address_label(&hit.name, &hit.components);
            }
        }
        let best_cand_d = candidates
            .iter()
            .map(|c| c.2.distance_m)
            .fold(f64::INFINITY, f64::min);
        if candidates.len() > shard_cand_start
            && best_cand_d <= 35.0
            && (!multi_shard_overlap || shard_has_region)
        {
            break;
        }
        if fallback_admin_hit.is_none() && candidates.is_empty() {
            fallback_admin_hit = probe_wilderness_admin_fallback(
                &probe,
                &shard_ctx.locals,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
        }
    }

    if candidates.is_empty() {
        if let Some(fb) = fallback_admin_hit {
            candidates.push(fb);
        }
    }

    let results = dedup_reverse_hits(candidates, limit);
    Ok(Step::Done(TxgReverseResponse {
        lat,
        lon,
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

fn build_addr_reverse_hit(
    shard_id: &str,
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    spec: &AddrHitSpec<'_>,
) -> RankedRevHit {
    let mut c = resolve_txg_admin_for_entity(
        macros,
        locals,
        spec.lat,
        spec.lon,
        spec.parent_admins,
        spec.locality_override,
    );
    if !spec.postcode.is_empty() {
        c.postcode = Some(spec.postcode.to_string());
    }
    let is_unattached_parcel = spec.is_parcel && spec.street_name.is_empty();
    let name = if is_unattached_parcel {
        if !spec.housenumber.is_empty() {
            c.housenumber = Some(spec.housenumber.to_string());
        }
        format!("Parcel {}", spec.apn)
    } else {
        c.housenumber = Some(spec.housenumber.to_string());
        c.street = Some(spec.street_name.to_string());
        format!("{} {}", spec.housenumber, spec.street_name)
    };
    let label = format_address_label(&name, &c);
    let tier = if is_unattached_parcel {
        if spec.dist_m <= 60.0 {
            2
        } else if spec.dist_m <= 140.0 {
            3
        } else {
            4
        }
    } else if spec.dist_m <= 60.0 {
        1
    } else if spec.dist_m <= 140.0 {
        3
    } else {
        4
    };
    let sort_d = if spec.is_parcel && !is_unattached_parcel && spec.dist_m <= 25.0 {
        spec.dist_m * 0.85
    } else {
        spec.dist_m
    };
    let conf = (0.98 - spec.dist_m / 400.0).clamp(0.55, 0.99);
    (
        tier,
        sort_d,
        TxgReverseHit {
            label,
            name,
            lat: spec.lat,
            lon: spec.lon,
            layer: if spec.is_parcel { "parcel" } else { "address" }.to_string(),
            match_level: if spec.is_parcel { "parcel" } else { "rooftop" }.to_string(),
            distance_m: (spec.dist_m * 10.0).round() / 10.0,
            confidence: (conf * 1000.0).round() / 1000.0,
            shard_id: shard_id.to_string(),
            housenumber: (!spec.housenumber.is_empty()).then(|| spec.housenumber.to_string()),
            apn: (!spec.apn.is_empty()).then(|| spec.apn.to_string()),
            components: c,
            properties: None,
        },
    )
}

fn probe_shard_rgeo(
    probe: &ReverseProbe<'_>,
    multi_shard_overlap: bool,
    cache: &mut TxgCache,
    candidates: &mut Vec<RankedRevHit>,
    missing: &mut Vec<RangeReq>,
) -> Result<RgeoOutcome> {
    let ReverseProbe {
        shard_path,
        root,
        lat,
        lon,
        p_cell,
        limit,
    } = *probe;
    let mut out = RgeoOutcome {
        used_rgeo: false,
        best_dist_m: f64::INFINITY,
        missing_postcode: false,
        missing_locality: false,
        cand_range: None,
        early_exit: false,
    };
    if root.rgeo_fences.is_empty() {
        return Ok(out);
    }

    let mut rgeo_fences: Vec<RgeoFence> = Vec::new();
    let p_idx = root.rgeo_fences.partition_point(|f| f.last_s2_cell < p_cell);
    for offset in [0isize, -1, 1, -2, 2] {
        let ni = p_idx as isize + offset;
        if ni >= 0 && (ni as usize) < root.rgeo_fences.len() {
            push_unique_fence(
                &mut rgeo_fences,
                root.rgeo_fences[ni as usize],
                48,
                |f| f.block.offset,
            );
        }
    }
    for &(rad_m, max_cells, per_cell) in
        &[(25.0_f64, 8usize, 10usize), (60.0, 6, 8), (150.0, 6, 6), (250.0, 8, 4)]
    {
        let cap = cover_point(lat, lon, rad_m, max_cells);
        collect_s2_fences_for_cells(
            &mut rgeo_fences,
            cap.cells(),
            per_cell,
            48,
            |lo, hi, lim| root.find_rgeo_tiles_for_s2_range(lo, hi, lim),
            |f| f.block.offset,
        );
    }

    let mut rgeo_tiles = Vec::new();
    for rf in &rgeo_fences {
        if let Some(tile) =
            cache.get_shard_rgeo_tile(shard_path, root.compression, rf.block, missing)?
        {
            rgeo_tiles.push(tile);
        }
    }
    let admin_names = if !root.admin_names_block.is_empty() {
        cache.get_shard_admin_names(
            shard_path,
            root.compression,
            root.admin_names_block,
            missing,
        )?
    } else {
        None
    };
    if !missing.is_empty() {
        return Ok(out);
    }

    // Lazily expand to 350 m (matching SQLite's reverse radius) when no rooftop sits within 250 m.
    let mut max_rgeo_d = 250.0;
    let has_within_250 = rgeo_tiles.iter().any(|tile| {
        tile.addrs
            .iter()
            .any(|a| haversine_meters(lat, lon, a.lat, a.lon) <= 250.0)
    });
    if !has_within_250 {
        max_rgeo_d = 350.0;
        let before_fences = rgeo_fences.len();
        let wide_cap_limit = (before_fences + 16).min(64);
        let wide_cap = cover_point(lat, lon, 350.0, 12);
        collect_s2_fences_for_cells(
            &mut rgeo_fences,
            wide_cap.cells(),
            2,
            wide_cap_limit,
            |lo, hi, lim| root.find_rgeo_tiles_for_s2_range(lo, hi, lim),
            |f| f.block.offset,
        );
        for rf in &rgeo_fences[before_fences..] {
            if let Some(tile) =
                cache.get_shard_rgeo_tile(shard_path, root.compression, rf.block, missing)?
            {
                rgeo_tiles.push(tile);
            }
        }
        if !missing.is_empty() {
            return Ok(out);
        }
    }

    let mut rgeo_hits: Vec<(f64, &RgeoStreet, &RgeoAddr)> = Vec::new();
    for tile in &rgeo_tiles {
        for a in &tile.addrs {
            let d = haversine_meters(lat, lon, a.lat, a.lon);
            if d <= max_rgeo_d {
                if let Some(st) = tile.streets.get(a.street_idx as usize) {
                    rgeo_hits.push((d, st, a));
                }
            }
        }
    }
    if rgeo_hits.is_empty() {
        return Ok(out);
    }

    out.used_rgeo = true;
    rgeo_hits.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.best_dist_m = rgeo_hits[0].0;
    let synth_macros = admin_names.unwrap_or_default();
    let before_len = candidates.len();
    for (d, st, a) in rgeo_hits.into_iter().take(limit * 2) {
        let ranked = build_addr_reverse_hit(
            &root.shard_id,
            &synth_macros,
            &[],
            &AddrHitSpec {
                dist_m: d,
                lat: a.lat,
                lon: a.lon,
                housenumber: &a.housenumber,
                street_name: &st.name,
                postcode: &a.postcode,
                apn: &a.apn,
                is_parcel: a.is_parcel,
                parent_admins: st.parent_admins,
                locality_override: a.locality_override,
            },
        );
        if a.postcode.is_empty() {
            out.missing_postcode = true;
        }
        if ranked.2.components.locality.is_none() {
            out.missing_locality = true;
        }
        candidates.push(ranked);
    }
    out.cand_range = Some((before_len, candidates.len()));
    // Provably lossless 1-RTT fast path: POI tier-1 uses `sort_d = d_poi + 3.0 >= 3.0`,
    // so a rooftop within 3.0 m cannot be outranked by any POI in Stage 3 `ENTS`.
    let best_has_region = candidates[before_len..]
        .first()
        .is_some_and(|c| c.2.components.region.is_some());
    out.early_exit = candidates.len() > before_len
        && out.best_dist_m <= 3.0
        && !out.missing_locality
        && !out.missing_postcode
        && (!multi_shard_overlap || best_has_region);
    Ok(out)
}

fn load_shard_reverse_context(
    probe: &ReverseProbe<'_>,
    poi_only_fast_path: bool,
    need_admin_backfill: bool,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<ReverseShardCtx> {
    let ReverseProbe {
        shard_path,
        root,
        lat,
        lon,
        p_cell,
        ..
    } = *probe;
    let mut ent_fences: Vec<EntFence> = Vec::new();
    if !poi_only_fast_path {
        for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
            push_unique_fence(&mut ent_fences, ef, 40, |f| f.block.offset);
        }
        for &(rad_m, max_cells, per_cell) in &[(200.0_f64, 8usize, 6usize), (600.0, 8, 3)] {
            let cap = cover_point(lat, lon, rad_m, max_cells);
            collect_s2_fences_for_cells(
                &mut ent_fences,
                cap.cells(),
                per_cell,
                40,
                |lo, hi, lim| root.find_ent_blocks_for_s2_range(lo, hi, lim),
                |f| f.block.offset,
            );
        }
    }

    let mut poi_fences: Vec<PoiFence> = Vec::new();
    if !root.poi_fences.is_empty() {
        let poi_cap_limit = if poi_only_fast_path { 8 } else { 12 };
        for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
            push_unique_fence(&mut poi_fences, pf, poi_cap_limit, |f| f.block.offset);
        }
        let rings: &[(f64, usize)] = if poi_only_fast_path {
            &[(50.0, 6), (80.0, 6)]
        } else {
            &[(60.0, 6), (250.0, 6)]
        };
        for &(rad, mc) in rings {
            let cap = cover_point(lat, lon, rad, mc);
            collect_s2_fences_for_cells(
                &mut poi_fences,
                cap.cells(),
                4,
                poi_cap_limit,
                |lo, hi, lim| root.find_poi_blocks_for_s2_range(lo, hi, lim),
                |f| f.block.offset,
            );
        }
    }

    let mut admin_fences: Vec<AdminFence> = Vec::new();
    if !poi_only_fast_path || need_admin_backfill {
        let admin_cap = cover_point(
            lat,
            lon,
            if poi_only_fast_path { 2_500.0 } else { 6_000.0 },
            if poi_only_fast_path { 4 } else { 8 },
        );
        let max_af = if poi_only_fast_path { 2 } else { 4 };
        collect_s2_fences_for_cells(
            &mut admin_fences,
            admin_cap.cells(),
            2,
            max_af,
            |lo, hi, lim| root.find_admin_blocks_for_s2_range(lo, hi, lim),
            |f| f.block.offset,
        );
    }

    let mut nearby_ents: Vec<TxgEntity> = Vec::new();
    let mut seen_ent_hids: HashSet<u32> = HashSet::new();
    for ef in ent_fences {
        if let Some(rows) = cache.get_shard_ent_block(shard_path, root.compression, ef, missing)? {
            for e in rows.iter() {
                if seen_ent_hids.insert(e.hilbert_id) {
                    nearby_ents.push(e.clone());
                }
            }
        }
    }
    for pf in poi_fences {
        if let Some(rows) = cache.get_shard_poi_block(shard_path, root.compression, pf, missing)? {
            for e in rows.iter() {
                if seen_ent_hids.insert(e.hilbert_id) {
                    nearby_ents.push(e.clone());
                }
            }
        }
    }
    let macros = cache
        .get_shard_admin_names(
            shard_path,
            root.compression,
            root.admin_names_block,
            missing,
        )?
        .unwrap_or_default();
    let mut locals: Vec<TxgAdmin> = Vec::new();
    for af in admin_fences {
        if let Some(rows) =
            cache.get_shard_admin_block(shard_path, root.compression, af.block, missing)?
        {
            locals.extend(rows.iter().cloned());
        }
    }
    Ok(ReverseShardCtx {
        nearby_ents,
        macros,
        locals,
    })
}

fn load_macro_polys_for_point(
    probe: &ReverseProbe<'_>,
    max_polys: usize,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<TxgAdmin>> {
    let mut poly_macros: Vec<TxgAdmin> = Vec::new();
    for mp in probe.root.find_macro_polys_for_point(probe.lat, probe.lon, max_polys) {
        if let Some(rows) = cache.get_shard_admin_block(
            probe.shard_path,
            probe.root.compression,
            mp.block,
            missing,
        )? {
            poly_macros.extend(rows.iter().cloned());
        }
    }
    Ok(poly_macros)
}

fn backfill_rgeo_components(
    probe: &ReverseProbe<'_>,
    locals: &[TxgAdmin],
    rgeo_cands: &mut [RankedRevHit],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let mut need_macro_poly = false;
    for (_, _, hit) in rgeo_cands.iter_mut() {
        let loc_comps = resolve_txg_admin_for_point(&[], locals, hit.lat, hit.lon);
        if hit.components.merge_missing_from(&loc_comps) {
            hit.label = format_address_label(&hit.name, &hit.components);
        }
        if hit.components.locality.is_none() {
            need_macro_poly = true;
        }
    }
    if !need_macro_poly {
        return Ok(());
    }
    let poly_macros = load_macro_polys_for_point(probe, 16, cache, missing)?;
    if !missing.is_empty() || poly_macros.is_empty() {
        return Ok(());
    }
    for (_, _, hit) in rgeo_cands.iter_mut() {
        if hit.components.locality.is_none() {
            let mp_comps = resolve_txg_admin_for_point(&poly_macros, locals, hit.lat, hit.lon);
            if mp_comps.locality.is_some() && hit.components.merge_missing_from(&mp_comps) {
                hit.label = format_address_label(&hit.name, &hit.components);
            }
        }
    }
    Ok(())
}

fn load_and_emit_street_addrs(
    probe: &ReverseProbe<'_>,
    ctx: &ReverseShardCtx,
    streets: &[(&TxgEntity, f64, f64, f64)],
    cache: &mut TxgCache,
    candidates: &mut Vec<RankedRevHit>,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let ReverseProbe {
        shard_path,
        root,
        lat,
        lon,
        limit,
        ..
    } = *probe;
    let macros = ctx.macros.as_slice();
    let locals = ctx.locals.as_slice();
    let mut addr_hits: Vec<(f64, &TxgEntity, TxgAddr)> = Vec::new();
    for &(st, _, _, _) in streets.iter().take(16) {
        if st.flags & ENT_FLAG_HAS_ADDRS == 0 {
            continue;
        }
        for af in root.find_addr_blocks(st.hilbert_id, None, 16) {
            if let Some(rows) =
                cache.get_shard_addr_block(shard_path, root.compression, af.block, missing)?
            {
                for a in rows.iter() {
                    if a.street_hilbert_id == st.hilbert_id && !a.is_range_anchor {
                        let d = haversine_meters(lat, lon, a.lat, a.lon);
                        if d <= 250.0 {
                            addr_hits.push((d, st, a.clone()));
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(());
    }
    addr_hits.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (d, st, a) in addr_hits.into_iter().take(limit * 2) {
        candidates.push(build_addr_reverse_hit(
            &root.shard_id,
            macros,
            locals,
            &AddrHitSpec {
                dist_m: d,
                lat: a.lat,
                lon: a.lon,
                housenumber: &a.housenumber,
                street_name: &st.name,
                postcode: &a.postcode,
                apn: &a.apn,
                is_parcel: a.is_parcel,
                parent_admins: st.parent_admins,
                locality_override: a.locality_override,
            },
        ));
    }
    Ok(())
}

fn emit_nearby_pois_and_streets(
    probe: &ReverseProbe<'_>,
    ctx: &ReverseShardCtx,
    streets: &[(&TxgEntity, f64, f64, f64)],
    candidates: &mut Vec<RankedRevHit>,
) {
    let shard_id = probe.root.shard_id.as_str();
    let (lat, lon) = (probe.lat, probe.lon);
    let nearby_ents = ctx.nearby_ents.as_slice();
    let macros = ctx.macros.as_slice();
    let locals = ctx.locals.as_slice();
    for poi in nearby_ents.iter().filter(|e| is_poi_layer(e.layer)) {
        let d = haversine_meters(lat, lon, poi.lat, poi.lon);
        if d > 120.0 {
            continue;
        }
        let poi_comps = resolve_txg_admin_for_entity(
            macros,
            locals,
            poi.lat,
            poi.lon,
            poi.parent_admins,
            NO_ADMIN,
        );
        let label = format_address_label(&poi.name, &poi_comps);
        let tier = if d <= 25.0 {
            1
        } else if d <= 50.0 {
            2
        } else {
            3
        };
        let sort_d = if tier == 1 { d + 3.0 } else { d };
        let conf = (0.90 - d / 300.0).clamp(0.50, 0.90);
        candidates.push((
            tier,
            sort_d,
            TxgReverseHit {
                label,
                name: poi.name.clone(),
                lat: poi.lat,
                lon: poi.lon,
                layer: layer_name(poi.layer).to_string(),
                match_level: "poi".to_string(),
                distance_m: (d * 10.0).round() / 10.0,
                confidence: (conf * 1000.0).round() / 1000.0,
                shard_id: shard_id.to_string(),
                housenumber: None,
                apn: None,
                components: poi_comps,
                properties: None,
            },
        ));
    }

    for &(st, d, pla, plo) in streets.iter().take(2) {
        let mut c = resolve_txg_admin_for_entity(macros, locals, pla, plo, st.parent_admins, NO_ADMIN);
        c.street = Some(st.name.clone());
        let label = format_address_label(&st.name, &c);
        let st_tier = if d <= 45.0 { 3 } else { 4 };
        candidates.push((
            st_tier,
            d,
            TxgReverseHit {
                label,
                name: st.name.clone(),
                lat: pla,
                lon: plo,
                layer: "street".to_string(),
                match_level: "street".to_string(),
                distance_m: (d * 10.0).round() / 10.0,
                confidence: (0.82 - d / 1500.0).clamp(0.35, 0.82),
                shard_id: shard_id.to_string(),
                housenumber: None,
                apn: None,
                components: c,
                properties: None,
            },
        ));
    }
}

fn pick_wilderness_admin(comps: &TxgComponents) -> Option<(String, &'static str)> {
    if let Some(ref loc) = comps.locality {
        Some((loc.clone(), "locality"))
    } else if let Some(ref reg) = comps.region {
        Some((reg.clone(), "region"))
    } else {
        comps.country.as_ref().map(|c| (c.clone(), "country"))
    }
}

fn probe_wilderness_admin_fallback(
    probe: &ReverseProbe<'_>,
    locals: &[TxgAdmin],
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RankedRevHit>> {
    let poly_macros = load_macro_polys_for_point(probe, 24, cache, missing)?;
    if !missing.is_empty() {
        return Ok(None);
    }
    let base_comps = resolve_txg_admin_for_point(&poly_macros, locals, probe.lat, probe.lon);
    let Some((name, layer)) = pick_wilderness_admin(&base_comps) else {
        return Ok(None);
    };
    let label = format_address_label(&name, &base_comps);
    Ok(Some((
        5,
        0.0,
        TxgReverseHit {
            label,
            name,
            lat: probe.lat,
            lon: probe.lon,
            layer: layer.to_string(),
            match_level: layer.to_string(),
            distance_m: 0.0,
            confidence: 0.55,
            shard_id: probe.root.shard_id.clone(),
            housenumber: None,
            apn: None,
            components: base_comps,
            properties: None,
        },
    )))
}

fn dedup_reverse_hits(mut candidates: Vec<RankedRevHit>, limit: usize) -> Vec<TxgReverseHit> {
    // Backfill missing `country` / `region` from sibling reverse hits at the same coordinate
    // sharing the same unambiguous region, county, or locality (e.g. a venue 15m from a street).
    let mut reg_to_ctry: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_ctry: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_ctry: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_reg: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_reg: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();
    let record = |map: &mut std::collections::HashMap<String, Option<String>>,
                  k: Option<&str>,
                  v: Option<&str>| {
        let (Some(k), Some(v)) = (k, v) else {
            return;
        };
        let kn = texspace_text::normalize_attribute(k);
        if kn.is_empty() {
            return;
        }
        map.entry(kn)
            .and_modify(|cur| {
                if cur.as_deref() != Some(v) {
                    *cur = None;
                }
            })
            .or_insert_with(|| Some(v.to_string()));
    };
    for (_, dist, hit) in &candidates {
        if *dist > 500.0 {
            continue;
        }
        let c = &hit.components;
        record(&mut reg_to_ctry, c.region.as_deref(), c.country.as_deref());
        record(&mut cnty_to_ctry, c.county.as_deref(), c.country.as_deref());
        record(&mut loc_to_ctry, c.locality.as_deref(), c.country.as_deref());
        record(&mut cnty_to_reg, c.county.as_deref(), c.region.as_deref());
        record(&mut loc_to_reg, c.locality.as_deref(), c.region.as_deref());
    }
    let lookup = |map: &std::collections::HashMap<String, Option<String>>,
                  k: Option<&str>|
     -> Option<String> {
        let kn = texspace_text::normalize_attribute(k?);
        if kn.is_empty() {
            return None;
        }
        map.get(&kn).and_then(|v| v.clone())
    };
    for (_, dist, hit) in &mut candidates {
        if *dist > 500.0 {
            continue;
        }
        let mut changed = false;
        if hit.components.region.is_none() {
            if let Some(reg) = lookup(&cnty_to_reg, hit.components.county.as_deref())
                .or_else(|| lookup(&loc_to_reg, hit.components.locality.as_deref()))
            {
                hit.components.region = Some(reg);
                changed = true;
            }
        }
        if hit.components.country.is_none() && hit.components.country_code.is_none() {
            if let Some(ctry) = lookup(&reg_to_ctry, hit.components.region.as_deref())
                .or_else(|| lookup(&cnty_to_ctry, hit.components.county.as_deref()))
                .or_else(|| lookup(&loc_to_ctry, hit.components.locality.as_deref()))
            {
                hit.components.country = Some(ctry);
                changed = true;
            }
        }
        if changed {
            hit.components.sync_country_code();
            hit.label = format_address_label(&hit.name, &hit.components);
        }
    }

    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            // When overlapping border shards both return close candidates in the same tier,
            // prefer the shard whose region polygon owns the coordinate.
            let a_reg = a.2.components.region.is_some();
            let b_reg = b.2.components.region.is_some();
            if a_reg != b_reg && (a.1 - b.1).abs() <= 15.0 {
                b_reg.cmp(&a_reg)
            } else {
                a.1.total_cmp(&b.1)
            }
        })
    });
    let mut results = Vec::with_capacity(limit);
    for (_, _, hit) in candidates {
        let dup = results.iter().any(|e: &TxgReverseHit| {
            e.name.eq_ignore_ascii_case(&hit.name)
                && haversine_meters(e.lat, e.lon, hit.lat, hit.lon) < 40.0
        });
        if !dup {
            results.push(hit);
            if results.len() >= limit {
                break;
            }
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wilderness_admin_fallback_preserves_exact_admin_layer() {
        let loc_c = TxgComponents {
            locality: Some("Yosemite Village".into()),
            region: Some("California".into()),
            country: Some("United States".into()),
            ..TxgComponents::default()
        };
        assert_eq!(
            pick_wilderness_admin(&loc_c),
            Some(("Yosemite Village".into(), "locality"))
        );

        let reg_c = TxgComponents {
            region: Some("Alaska".into()),
            country: Some("United States".into()),
            ..TxgComponents::default()
        };
        assert_eq!(pick_wilderness_admin(&reg_c), Some(("Alaska".into(), "region")));

        let ctry_c = TxgComponents {
            country: Some("Antarctica".into()),
            ..TxgComponents::default()
        };
        assert_eq!(
            pick_wilderness_admin(&ctry_c),
            Some(("Antarctica".into(), "country"))
        );
        assert_eq!(pick_wilderness_admin(&TxgComponents::default()), None);
    }
}
