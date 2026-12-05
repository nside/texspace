//! Sans-I/O reverse geocoding (`step_reverse`) over TXG shards.

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{cover_point, haversine_meters};

use crate::codec::NO_ADMIN;
use crate::format::*;
use crate::overlay::collect_overlay_reverse_hits;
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
        // Stage 2: Load shard root.
        let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
            return Ok(Step::NeedRanges(missing));
        };

        // Stage 3: Compute S2 cap covering around `(lat, lon)` -> fetch ENTS + ADMIN_MACRO + ADMIN in 1 parallel RTT!
        let ent_cap = cover_point(lat, lon, 600.0, 8);
        let mut ent_fences: Vec<EntFence> = Vec::new();
        for &c in ent_cap.cells() {
            let cid = CellId(c);
            for ef in root.find_ent_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2) {
                if ent_fences.len() < 8 && !ent_fences.iter().any(|x| x.block.offset == ef.block.offset) {
                    ent_fences.push(ef);
                }
            }
        }
        let admin_cap = cover_point(lat, lon, 6_000.0, 8);
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        for &c in admin_cap.cells() {
            let cid = CellId(c);
            for af in root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2) {
                if admin_fences.len() < 4 && !admin_fences.iter().any(|x| x.block.offset == af.block.offset)
                {
                    admin_fences.push(af);
                }
            }
        }

        let mut nearby_ents: Vec<TxgEntity> = Vec::new();
        for ef in ent_fences {
            if let Some(rows) = cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
            {
                nearby_ents.extend(rows);
            }
        }
        let macros = cache
            .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
            .unwrap_or_default();
        let mut locals: Vec<TxgAdmin> = Vec::new();
        for af in admin_fences {
            if let Some(rows) = cache.get_shard_admin_block(&shard_path, root.compression, af.block, &mut missing)?
            {
                locals.extend(rows);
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
        let mut addr_hits: Vec<(f64, &TxgEntity, TxgAddr)> = Vec::new();
        for &(st, _) in streets.iter().take(10) {
            if st.flags & ENT_FLAG_HAS_ADDRS == 0 {
                continue;
            }
            let fences = root.find_addr_blocks(st.hilbert_id, None, 8);
            for af in fences {
                if let Some(rows) = cache.get_shard_addr_block(&shard_path, root.compression, af.block, &mut missing)?
                {
                    for a in rows {
                        if a.street_hilbert_id == st.hilbert_id {
                            let d = haversine_meters(lat, lon, a.lat, a.lon);
                            if d <= 250.0 {
                                addr_hits.push((d, st, a));
                            }
                        }
                    }
                }
            }
        }
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }

        let base_comps = resolve_txg_admin_for_point(&macros, &locals, lat, lon);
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
            let tier = if d <= 60.0 { 1 } else { 3 };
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
                let tier = if d <= 25.0 { 1 } else if d <= 120.0 { 2 } else { 3 };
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

        if candidates.len() > before_len {
            break;
        }
        if fallback_admin_hit.is_none() {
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

