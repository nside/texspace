//! Sans-I/O reverse geocoding (`step_reverse`) over TXG shards.

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{cover_point, haversine_meters};

use crate::codec::{NO_ADMIN, s2_cell_l30};
use crate::format::*;
use crate::overlay::collect_overlay_reverse_hits;
use crate::v3::PoiFence;
use super::admin::*;
use super::cache::TxgCache;
use super::router::pick_shards_for_point;
use super::types::*;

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
    // When multiple shard bounding boxes overlap near a state/country border, try the smallest
    // enclosing shard first and only cascade to the next covering shard if no local feature matched.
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

    let mut fallback_admin_hit: Option<(u8, f64, TxgReverseHit)> = None;
    let mut candidates: Vec<(u8, f64, TxgReverseHit)> = overlay_rev;

    for (shard_path, root_hint) in shard_cands {
        // Stage 2: Load shard root (on TXS3, `0..shard_root_end` ALSO decodes `ADMIN_NAMES`!).
        let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
            return Ok(Step::NeedRanges(missing));
        };

        // TXS3 1-RTT Hilbert `RGEO` Spatial Reverse Fast Path!
        // Probe the exact `s2_cell_l30(lat, lon)` tile FIRST so dense urban S2 coverings never
        // fill the tile budget in Hilbert order before reaching `(lat, lon)` itself!
        let p_cell = s2_cell_l30(lat, lon);
        let mut shard_used_rgeo = false;
        let mut best_rgeo_d = f64::INFINITY;
        let mut rgeo_missing_postcode = false;
        if root.version >= 3 && !root.rgeo_fences.is_empty() {
            let mut rgeo_fences: Vec<crate::v3::RgeoFence> = Vec::new();
            let push_rgeo = |fences: &mut Vec<crate::v3::RgeoFence>,
                             rf: crate::v3::RgeoFence,
                             cap_n: usize| {
                if fences.len() < cap_n
                    && !fences.iter().any(|x| x.block.offset == rf.block.offset)
                {
                    fences.push(rf);
                }
            };
            for rf in root.find_rgeo_tiles_for_s2_range(p_cell, p_cell, 1) {
                push_rgeo(&mut rgeo_fences, rf, 8);
            }
            for &(rad_m, max_cells) in &[(120.0_f64, 6usize), (250.0, 8)] {
                let rgeo_cap = cover_point(lat, lon, rad_m, max_cells);
                for &c in rgeo_cap.cells() {
                    let cid = CellId(c);
                    for rf in
                        root.find_rgeo_tiles_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                    {
                        push_rgeo(&mut rgeo_fences, rf, 8);
                    }
                }
            }
            let mut rgeo_tiles = Vec::new();
            for rf in &rgeo_fences {
                if let Some(tile) =
                    cache.get_shard_rgeo_tile(&shard_path, root.compression, rf.block, &mut missing)?
                {
                    rgeo_tiles.push(tile);
                }
            }
            let admin_names = if !root.admin_names_block.is_empty() {
                cache.get_shard_admin_names(
                    &shard_path,
                    root.compression,
                    root.admin_names_block,
                    &mut missing,
                )?
            } else {
                None
            };
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            // Check whether the fast 250 m ring found any rooftop; if not, expand lazily to 350 m
            // (matching SQLite's 350 m reverse radius) BEFORE borrowing `rgeo_tiles` into `rgeo_hits`.
            let mut max_rgeo_d = 250.0;
            let has_within_250 = rgeo_tiles.iter().any(|tile| {
                tile.addrs
                    .iter()
                    .any(|a| haversine_meters(lat, lon, a.lat, a.lon) <= 250.0)
            });
            if !has_within_250 {
                max_rgeo_d = 350.0;
                let before_fences = rgeo_fences.len();
                let wide_cap = cover_point(lat, lon, 350.0, 12);
                for &c in wide_cap.cells() {
                    let cid = CellId(c);
                    for rf in
                        root.find_rgeo_tiles_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                    {
                        push_rgeo(&mut rgeo_fences, rf, 12);
                    }
                }
                if rgeo_fences.len() > before_fences {
                    for rf in &rgeo_fences[before_fences..] {
                        if let Some(tile) = cache.get_shard_rgeo_tile(
                            &shard_path,
                            root.compression,
                            rf.block,
                            &mut missing,
                        )? {
                            rgeo_tiles.push(tile);
                        }
                    }
                    if !missing.is_empty() {
                        return Ok(Step::NeedRanges(missing));
                    }
                }
            }
            let mut rgeo_hits: Vec<(f64, &crate::v3::RgeoStreet, &crate::v3::RgeoAddr)> = Vec::new();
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
            if !rgeo_hits.is_empty() {
                shard_used_rgeo = true;
                rgeo_hits.sort_by(|a, b| a.0.total_cmp(&b.0));
                best_rgeo_d = rgeo_hits[0].0;
                let synth_macros = admin_names.unwrap_or_default();
                let before_len = candidates.len();
                for (d, st, a) in rgeo_hits.into_iter().take(limit * 2) {
                    let mut c = resolve_txg_admin_for_entity(
                        &synth_macros,
                        &[],
                        a.lat,
                        a.lon,
                        st.parent_admins,
                        a.locality_override,
                    );
                    if !a.postcode.is_empty() {
                        c.postcode = Some(a.postcode.clone());
                    } else {
                        rgeo_missing_postcode = true;
                    }
                    c.housenumber = Some(a.housenumber.clone());
                    c.street = Some(st.name.clone());
                    let name = format!("{} {}", a.housenumber, st.name);
                    let label = format_address_label(&name, &c);
                    let tier = if d <= 60.0 {
                        1
                    } else if d <= 140.0 {
                        3
                    } else {
                        4
                    };
                    let sort_d = if a.is_parcel && d <= 25.0 { d * 0.85 } else { d };
                    let conf = (0.98 - d / 400.0).clamp(0.55, 0.99);
                    candidates.push((
                        tier,
                        sort_d,
                        TxgReverseHit {
                            label,
                            name,
                            lat: a.lat,
                            lon: a.lon,
                            layer: if a.is_parcel { "parcel" } else { "address" }.to_string(),
                            match_level: if a.is_parcel { "parcel" } else { "rooftop" }.to_string(),
                            distance_m: (d * 10.0).round() / 10.0,
                            confidence: (conf * 1000.0).round() / 1000.0,
                            shard_id: root.shard_id.clone(),
                            housenumber: Some(a.housenumber.clone()),
                            apn: if a.apn.is_empty() { None } else { Some(a.apn.clone()) },
                            components: c,
                            properties: None,
                        },
                    ));
                }
                // Provably lossless 1-RTT fast path: POI tier-1 uses `sort_d = d_poi + 3.0 >= 3.0`,
                // so a rooftop within 3.0 m cannot be outranked by any POI in Stage 3 `ENTS`.
                // Beyond 3.0 m, retain `rgeo_hits`, fall through to Stage 3 for nearby POIs/landmarks,
                // and still skip Stage 4 `ADDR` fetches via `shard_used_rgeo`.
                if candidates.len() > before_len && best_rgeo_d <= 3.0 {
                    break;
                }
            }
        }

        // Stage 3: Compute S2 cap covering around `(lat, lon)` -> fetch ENTS/POIS/ADMIN in 1 RTT.
        // Lossless urban fast-path: when `RGEO` already found a rooftop within <= 50 m and TXS3
        // `POIS` blocks are present, skip the 12 heavy `ENTS` blocks and scan only 1-2 `POIS`
        // blocks (so any Tier-1 POI within 25 m is still found losslessly!), and use cached
        // `ADMIN_NAMES` instead of monolithic `MACRO_ADMIN`!
        let poi_only_fast_path =
            shard_used_rgeo && best_rgeo_d <= 50.0 && !root.poi_fences.is_empty();
        let mut ent_fences: Vec<EntFence> = Vec::new();
        if !poi_only_fast_path {
            let mut push_ent = |ef: EntFence| {
                if ent_fences.len() < 12
                    && !ent_fences.iter().any(|x| x.block.offset == ef.block.offset)
                {
                    ent_fences.push(ef);
                }
            };
            for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
                push_ent(ef);
            }
            for &(rad_m, max_cells) in &[(200.0_f64, 6usize), (600.0, 8)] {
                let ent_cap = cover_point(lat, lon, rad_m, max_cells);
                for &c in ent_cap.cells() {
                    let cid = CellId(c);
                    for ef in
                        root.find_ent_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                    {
                        push_ent(ef);
                    }
                }
            }
        }
        let mut poi_fences: Vec<PoiFence> = Vec::new();
        if !root.poi_fences.is_empty() {
            let poi_cap_limit = if poi_only_fast_path { 2 } else { 4 };
            let poi_radius = if poi_only_fast_path { 80.0 } else { 250.0 };
            let mut push_poi = |pf: PoiFence| {
                if poi_fences.len() < poi_cap_limit
                    && !poi_fences.iter().any(|x| x.block.offset == pf.block.offset)
                {
                    poi_fences.push(pf);
                }
            };
            for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
                push_poi(pf);
            }
            let poi_cap = cover_point(lat, lon, poi_radius, 6);
            for &c in poi_cap.cells() {
                let cid = CellId(c);
                for pf in root.find_poi_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                {
                    push_poi(pf);
                }
            }
        }
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        if !poi_only_fast_path || rgeo_missing_postcode {
            let admin_cap = cover_point(lat, lon, if poi_only_fast_path { 1_500.0 } else { 6_000.0 }, if poi_only_fast_path { 2 } else { 8 });
            let max_af = if poi_only_fast_path { 1 } else { 4 };
            for &c in admin_cap.cells() {
                let cid = CellId(c);
                for af in
                    root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2)
                {
                    if admin_fences.len() < max_af
                        && !admin_fences.iter().any(|x| x.block.offset == af.block.offset)
                    {
                        admin_fences.push(af);
                    }
                }
            }
        }

        let mut nearby_ents: Vec<TxgEntity> = Vec::new();
        let mut seen_ent_hids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        for ef in ent_fences {
            if let Some(rows) = cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
            {
                for e in rows.iter() {
                    if seen_ent_hids.insert(e.hilbert_id) {
                        nearby_ents.push(e.clone());
                    }
                }
            }
        }
        for pf in poi_fences {
            if let Some(rows) = cache.get_shard_poi_block(&shard_path, root.compression, pf, &mut missing)?
            {
                for e in rows.iter() {
                    if seen_ent_hids.insert(e.hilbert_id) {
                        nearby_ents.push(e.clone());
                    }
                }
            }
        }
        let macros = if root.version >= 3 && !root.admin_names_block.is_empty() {
            cache
                .get_shard_admin_names(&shard_path, root.compression, root.admin_names_block, &mut missing)?
                .unwrap_or_default()
        } else {
            cache
                .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
                .unwrap_or_default()
        };
        let mut locals: Vec<TxgAdmin> = Vec::new();
        for af in admin_fences {
            if let Some(rows) = cache.get_shard_admin_block(&shard_path, root.compression, af.block, &mut missing)?
            {
                locals.extend(rows.iter().cloned());
            }
        }
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }

        // Rank closest streets & POIs.
        let mut streets: Vec<(&TxgEntity, f64)> = nearby_ents
            .iter()
            .filter(|e| e.layer == LAYER_STREET)
            .map(|e| (e, entity_dist_m(lat, lon, e)))
            .filter(|&(_, d)| d <= 1_500.0)
            .collect();
        streets.sort_by(|a, b| a.1.total_cmp(&b.1));
        streets.truncate(12);

        // Stage 4: Fetch ADDR blocks for the top 10 closest streets with addresses in parallel!
        // Skip Stage 4 when TXS3 `RGEO` already scanned every rooftop within 250 m of `(lat, lon)`.
        let mut addr_hits: Vec<(f64, &TxgEntity, TxgAddr)> = Vec::new();
        if !shard_used_rgeo {
            for &(st, _) in streets.iter().take(10) {
                if st.flags & ENT_FLAG_HAS_ADDRS == 0 {
                    continue;
                }
                let fences = root.find_addr_blocks(st.hilbert_id, None, 8);
                for af in fences {
                    if let Some(rows) =
                        cache.get_shard_addr_block(&shard_path, root.compression, af.block, &mut missing)?
                    {
                        for a in rows.iter() {
                            if a.street_hilbert_id == st.hilbert_id {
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
                return Ok(Step::NeedRanges(missing));
            }
        }

        let before_len = candidates.len();

        addr_hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (d, st, a) in addr_hits.into_iter().take(limit * 2) {
            let mut c = resolve_txg_admin_for_entity(
                &macros,
                &locals,
                a.lat,
                a.lon,
                st.parent_admins,
                a.locality_override,
            );
            if !a.postcode.is_empty() {
                c.postcode = Some(a.postcode.clone());
            }
            c.housenumber = Some(a.housenumber.clone());
            c.street = Some(st.name.clone());
            let name = format!("{} {}", a.housenumber, st.name);
            let label = format_address_label(&name, &c);
            let tier = if d <= 60.0 {
                1
            } else if d <= 140.0 {
                3
            } else {
                4
            };
            let sort_d = if a.is_parcel && d <= 25.0 { d * 0.85 } else { d };
            let conf = (0.98 - d / 400.0).clamp(0.55, 0.99);
            candidates.push((
                tier,
                sort_d,
                TxgReverseHit {
                    label,
                    name,
                    lat: a.lat,
                    lon: a.lon,
                    layer: if a.is_parcel { "parcel" } else { "address" }.to_string(),
                    match_level: if a.is_parcel { "parcel" } else { "rooftop" }.to_string(),
                    distance_m: (d * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    shard_id: root.shard_id.clone(),
                    housenumber: Some(a.housenumber),
                    apn: if a.apn.is_empty() { None } else { Some(a.apn) },
                    components: c,
                    properties: None,
                },
            ));
        }

        // Nearby POIs (`<= 250 m`, matching SQLite reverse POI radius).
        for poi in nearby_ents
            .iter()
            .filter(|e| matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE))
        {
            let d = haversine_meters(lat, lon, poi.lat, poi.lon);
            if d <= 250.0 {
                let poi_comps = resolve_txg_admin_for_entity(
                    &macros,
                    &locals,
                    poi.lat,
                    poi.lon,
                    poi.parent_admins,
                    NO_ADMIN,
                );
                let label = format_address_label(&poi.name, &poi_comps);
                let tier = if d <= 25.0 {
                    1
                } else if d <= 120.0 {
                    2
                } else if d <= 140.0 {
                    3
                } else {
                    4
                };
                let sort_d = if tier == 1 { d + 3.0 } else { d };
                let conf = (0.90 - d / 350.0).clamp(0.45, 0.90);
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
                        shard_id: root.shard_id.clone(),
                        housenumber: None,
                        apn: None,
                        components: poi_comps,
                        properties: None,
                    },
                ));
            }
        }

        // Closest street fallback.
        for &(st, d) in streets.iter().take(2) {
            let mut c = resolve_txg_admin_for_entity(
                &macros,
                &locals,
                st.lat,
                st.lon,
                st.parent_admins,
                NO_ADMIN,
            );
            c.street = Some(st.name.clone());
            let label = format_address_label(&st.name, &c);
            candidates.push((
                4,
                d,
                TxgReverseHit {
                    label,
                    name: st.name.clone(),
                    lat: st.lat,
                    lon: st.lon,
                    layer: "street".to_string(),
                    match_level: "street".to_string(),
                    distance_m: (d * 10.0).round() / 10.0,
                    confidence: (0.82 - d / 1500.0).clamp(0.35, 0.82),
                    shard_id: root.shard_id.clone(),
                    housenumber: None,
                    apn: None,
                    components: c,
                    properties: None,
                },
            ));
        }

        let best_cand_d = candidates
            .iter()
            .map(|c| c.2.distance_m)
            .fold(f64::INFINITY, f64::min);
        if candidates.len() > before_len && best_cand_d <= 80.0 {
            break;
        }
        if fallback_admin_hit.is_none() && candidates.is_empty() {
            // Lazy wilderness/ocean admin polygon PIP fallback: only fetch monolithic
            // `macro_admin_block` when zero streets, rooftops, or POIs exist near `(lat, lon)`.
            let poly_macros = if root.version >= 3 && !root.admin_names_block.is_empty() {
                let pm = cache
                    .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
                    .unwrap_or_default();
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
                pm
            } else {
                std::sync::Arc::clone(&macros)
            };
            let base_comps = resolve_txg_admin_for_point(&poly_macros, &locals, lat, lon);
            if let Some(loc) = base_comps
                .locality
                .clone()
                .or_else(|| base_comps.region.clone())
                .or_else(|| base_comps.country.clone())
            {
                let label = format_address_label(&loc, &base_comps);
                fallback_admin_hit = Some((
                    5,
                    0.0,
                    TxgReverseHit {
                        label,
                        name: loc,
                        lat,
                        lon,
                        layer: "locality".to_string(),
                        match_level: "locality".to_string(),
                        distance_m: 0.0,
                        confidence: 0.55,
                        shard_id: root.shard_id.clone(),
                        housenumber: None,
                        apn: None,
                        components: base_comps,
                        properties: None,
                    },
                ));
            }
        }
    }

    // Admin fallback if no local feature matched in any covering shard.
    if candidates.is_empty() {
        if let Some(fb) = fallback_admin_hit {
            candidates.push(fb);
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut results = Vec::with_capacity(limit);
    for (_, _, hit) in candidates {
        let dup = results.iter().any(|e: &TxgReverseHit| {
            e.name.eq_ignore_ascii_case(&hit.name) && haversine_meters(e.lat, e.lon, hit.lat, hit.lon) < 40.0
        });
        if !dup {
            results.push(hit);
            if results.len() >= limit {
                break;
            }
        }
    }

    Ok(Step::Done(TxgReverseResponse {
        lat,
        lon,
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

