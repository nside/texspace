//! Sans-I/O typeahead autocomplete (`step_autocomplete`) with highlight ranges.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{Footprint, cover_point, haversine_meters, parse_direct_location};
use texspace_text::{
    compute_highlights, is_bare_street_affix, normalize_attribute, normalize_housenumber,
    strip_directional_affix, tokenize,
};

use crate::codec::{NO_ADMIN, hn_sort_key};
use crate::format::*;
use crate::overlay::collect_overlay_search_hits;
use super::admin::*;
use super::cache::TxgCache;
use super::house::{
    block_overlaps_ranges, cell_overlaps_ranges, footprint_to_ranges, resolve_house_on_street,
};
use super::rank::{focus_proximity_bias, unpack_house_hit};
use super::router::pick_shard_for_point;
use super::types::*;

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
    let mut missing: Vec<RangeReq> = Vec::new();
    let overlay_hits = collect_overlay_search_hits(cache, trimmed, opts, true, &mut missing)?;

    // Case 1: Global place prefix in routed mode (no leading house number -> 1 RTT via router admin blocks!).
    if leading_hn.is_none() {
        if let TxgTarget::Routed { router_path } = target {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let norm_pref = normalize_attribute(trimmed);
            let fences = router.find_admin_prefix_blocks(&norm_pref, 2);
            let mut admin_hits: Vec<RouterAdminRow> = Vec::new();
            for f in fences {
                if let Some(rows) =
                    cache.get_router_admin_block(router_path, router.compression, f.block, &mut missing)?
                {
                    for r in rows {
                        if r.name_norm.starts_with(&norm_pref) {
                            admin_hits.push(r);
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
                    .map(|r| {
                        let pop = (r.pop_q8 as f64) / 255.0;
                        let score = 4.0 + pop * 3.0 + focus_proximity_bias(focus_pt, r.lat, r.lon);
                        let shard_id = router
                            .shards
                            .get(r.shard_idx as usize)
                            .map(|s| s.shard_id.clone())
                            .unwrap_or_default();
                        let hl = compute_highlights(&r.display_name, trimmed);
                        TxgHit {
                            label: r.display_name.clone(),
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
                        }
                    })
                    .collect();
                results.extend(overlay_hits);
                results.sort_by(|a, b| b.score.total_cmp(&a.score));
                // Deduplicate identical multi-shard countries/regions (e.g. "France", "California").
                let mut deduped: Vec<TxgHit> = Vec::with_capacity(limit);
                for cand in results {
                    let is_dup = deduped.iter().any(|e| {
                        e.layer == cand.layer
                            && e.label.eq_ignore_ascii_case(&cand.label)
                            && (e.lat - cand.lat).abs() < 0.05
                            && (e.lon - cand.lon).abs() < 0.05
                    });
                    if !is_dup {
                        deduped.push(cand);
                        if deduped.len() >= limit {
                            break;
                        }
                    }
                }
                return Ok(Step::Done(TxgSearchResponse {
                    query: prefix.to_string(),
                    count: deduped.len(),
                    results: deduped,
                    range_stats: cache.take_query_stats(),
                }));
            }
        }
    }

    // Case 2: Street/address prefix inside focused or routed shard!
    let (street_prefix, ctx_prefix) = if leading_hn.is_some() {
        if tokens.len() >= 2 {
            split_street_and_ctx(&tokens[1..])
        } else {
            (String::new(), None)
        }
    } else {
        (normalize_attribute(trimmed), None)
    };
    let allow_viewport_hn_scan = leading_hn.is_some() && focus_pt.is_some();
    if street_prefix.len() < 2 && !allow_viewport_hn_scan {
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    let mut derived_focus_pt = focus_pt;
    let (shard_path, root_hint) = match target {
        TxgTarget::SingleShard { shard_path } => (shard_path.clone(), None),
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            if let Some((fla, flo)) = focus_pt {
                if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                    (sd.rel_path.clone(), Some(sd.shard_root_end))
                } else {
                    return Ok(Step::Done(TxgSearchResponse {
                        query: prefix.to_string(),
                        count: 0,
                        results: Vec::new(),
                        range_stats: cache.take_query_stats(),
                    }));
                }
            } else {
                // Route via prefix lookup in `router.txg` — when trailing city/region prefix
                // (`ctx_prefix`, e.g. `"san f"` or `"san fran"`) is present, intersect with
                // `router.txg` admin prefix blocks ranked by population so unfocused checkout
                // autocomplete (`"4865 Mission St San F"`) jumps directly to the right metro shard!
                let mut bm = 0u128;
                for f in find_str_prefix_fences(&router.attr_fences, &street_prefix, 2) {
                    if let Some(rows) = cache.get_router_attr_block(
                        router_path,
                        router.compression,
                        f.block,
                        &mut missing,
                    )? {
                        for r in rows {
                            if r.attr_norm.starts_with(&street_prefix) {
                                bm |= r.shard_mask;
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
                                for r in rows {
                                    if r.name_norm.starts_with(ctx.as_str()) {
                                        admin_matches.push(r);
                                    }
                                }
                            }
                        }
                    }
                }
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
                let chosen_idx = if !admin_matches.is_empty() {
                    admin_matches.sort_by(|a, b| {
                        let a_in = bm == 0 || ((bm >> (a.shard_idx as u32).min(127)) & 1) != 0;
                        let b_in = bm == 0 || ((bm >> (b.shard_idx as u32).min(127)) & 1) != 0;
                        b_in.cmp(&a_in)
                            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
                            .then_with(|| a.name_norm.len().cmp(&b.name_norm.len()))
                    });
                    let best = &admin_matches[0];
                    derived_focus_pt = Some((best.lat, best.lon));
                    best.shard_idx as usize
                } else if bm != 0 {
                    bm.trailing_zeros() as usize
                } else {
                    0
                };
                let Some(sd) = router.shards.get(chosen_idx) else {
                    return Ok(Step::Done(TxgSearchResponse {
                        query: prefix.to_string(),
                        count: 0,
                        results: Vec::new(),
                        range_stats: cache.take_query_stats(),
                    }));
                };
                (sd.rel_path.clone(), Some(sd.shard_root_end))
            }
        }
    };
    let focus_pt = derived_focus_pt;

    let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
        return Ok(Step::NeedRanges(missing));
    };

    // Fetch matching `ATTR` prefix block(s) + `ADMIN_MACRO` (and viewport-local `ENTS` Hilbert
    // blocks when focused with a leading house number, enabling instant 4–8 char address typeahead!).
    let attr_fences = if street_prefix.len() >= 2 {
        find_str_prefix_fences(&root.attr_fences, &street_prefix, 4)
    } else {
        Vec::new()
    };
    let focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 30_000.0, 12));
    let mut matching_attrs: Vec<AttrRow> = Vec::new();
    let mut fallback_attrs: Vec<AttrRow> = Vec::new();
    for f in attr_fences {
        if let Some(rows) = cache.get_shard_attr_block(&shard_path, root.compression, f.block, &mut missing)?
        {
            for r in rows {
                if r.norm.starts_with(&street_prefix) {
                    if let Some(ref ffp) = focus_fp {
                        if r.footprint.overlaps(ffp) {
                            matching_attrs.push(r);
                        } else if fallback_attrs.len() < 32 {
                            fallback_attrs.push(r);
                        }
                    } else {
                        matching_attrs.push(r);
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
    let macros = cache
        .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
        .unwrap_or_default();

    // Fast viewport-local Hilbert `ENTS` scan for focused address prefixes (`"233 "`, `"10 D"`,
    // `"233 S Wa"`): finds nearby streets even when `street_prefix` is 0–1 chars or spans > 4 ATTR blocks!
    let mut viewport_streets: Vec<TxgEntity> = Vec::new();
    if let (Some(_), Some((fla, flo))) = (&leading_hn, focus_pt) {
        let vp_cap = cover_point(fla, flo, 2_800.0, 8);
        let mut vp_fences: Vec<EntFence> = Vec::new();
        for &c in vp_cap.cells() {
            let cid = CellId(c);
            for ef in root.find_ent_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 3) {
                if vp_fences.len() < 10
                    && !vp_fences.iter().any(|x| x.block.offset == ef.block.offset)
                {
                    vp_fences.push(ef);
                }
            }
        }
        let pref_nodir = strip_directional_affix(&street_prefix);
        for ef in vp_fences {
            if let Some(rows) =
                cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
            {
                for e in rows {
                    if e.layer != LAYER_STREET || (e.flags & ENT_FLAG_HAS_ADDRS) == 0 {
                        continue;
                    }
                    if haversine_meters(fla, flo, e.lat, e.lon) > 3_500.0 {
                        continue;
                    }
                    let sn = normalize_attribute(&e.name);
                    let sn_nodir = strip_directional_affix(&sn);
                    let ok = street_prefix.is_empty()
                        || sn.starts_with(&street_prefix)
                        || sn_nodir
                            .as_deref()
                            .is_some_and(|nd| nd.starts_with(&street_prefix))
                        || pref_nodir.as_deref().is_some_and(|np| {
                            !np.is_empty()
                                && (sn.starts_with(np)
                                    || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(np)))
                        });
                    if ok {
                        viewport_streets.push(e);
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Gather entity IDs from matched prefix attributes (preferring ones near `focus_pt`).
    // If nothing matched within 30 km, widen to shard-wide postings and let proximity bias rank them.
    let focus_ranges = if used_fallback {
        None
    } else {
        focus_fp.as_ref().map(footprint_to_ranges)
    };
    let mut cand_hids: Vec<u32> = Vec::new();
    for a in &matching_attrs {
        match &a.postings {
            AttrPostings::Inline(pairs) => {
                for &(c, hid) in pairs {
                    if focus_ranges.as_ref().is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                        cand_hids.push(hid);
                    }
                }
            }
            AttrPostings::Spilled {
                first_block,
                block_count,
            } => {
                let start = *first_block as usize;
                let end = (start + *block_count as usize).min(root.post_blocks.len());
                let mut chunks = 0usize;
                for pb in &root.post_blocks[start..end] {
                    if let Some(ref fr) = focus_ranges {
                        if !block_overlaps_ranges(pb.first_s2_cell, pb.last_s2_cell, fr) {
                            continue;
                        }
                    }
                    chunks += 1;
                    if chunks > 2 {
                        break;
                    }
                    if let Some(pairs) =
                        cache.get_shard_post_block(&shard_path, root.compression, pb.block, &mut missing)?
                    {
                        for (c, hid) in pairs {
                            if focus_ranges.as_ref().is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                                cand_hids.push(hid);
                                if cand_hids.len() >= 48 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }
    cand_hids.sort_unstable();
    cand_hids.dedup();
    cand_hids.truncate(32);

    // Fetch `ENTS` blocks.
    let mut ents: Vec<TxgEntity> = Vec::new();
    let mut seen_ent_blocks: HashSet<u64> = HashSet::new();
    for &hid in &cand_hids {
        if let Some(ef) = root.find_ent_block_by_id(hid) {
            if seen_ent_blocks.insert(ef.block.offset) {
                if let Some(rows) = cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
                {
                    for e in rows {
                        if cand_hids.binary_search(&e.hilbert_id).is_ok() {
                            ents.push(e);
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }
    if !viewport_streets.is_empty() {
        let mut seen_hids: HashSet<u32> = ents.iter().map(|e| e.hilbert_id).collect();
        for ve in viewport_streets {
            if seen_hids.insert(ve.hilbert_id) {
                ents.push(ve);
            }
        }
    }

    // Sort by focus proximity + popularity, then fetch ADDR + local ADMIN for top hits.
    ents.sort_by(|a, b| {
        let sa = a.popularity() + focus_proximity_bias(focus_pt, a.lat, a.lon);
        let sb = b.popularity() + focus_proximity_bias(focus_pt, b.lat, b.lon);
        sb.total_cmp(&sa)
    });
    ents.truncate(if leading_hn.is_some() && street_prefix.len() < 2 {
        28
    } else {
        16
    });

    let hn_key_opt = leading_hn.as_deref().map(hn_sort_key);
    let mut addr_map: HashMap<u32, Vec<TxgAddr>> = HashMap::new();
    let mut locals: Vec<TxgAdmin> = Vec::new();
    let mut seen_admin_blocks: HashSet<u64> = HashSet::new();

    for e in &ents {
        if let (Some(_), true) = (&leading_hn, e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0)) {
            let mut rows_out = Vec::new();
            for af in root.find_addr_blocks(e.hilbert_id, hn_key_opt, 2) {
                if let Some(rows) =
                    cache.get_shard_addr_block(&shard_path, root.compression, af.block, &mut missing)?
                {
                    for a in rows {
                        if a.street_hilbert_id == e.hilbert_id {
                            rows_out.push(a);
                        }
                    }
                }
            }
            addr_map.insert(e.hilbert_id, rows_out);
        }
        let fp = cover_point(e.lat, e.lon, 3_000.0, 4);
        for &c in fp.cells() {
            let cid = CellId(c);
            for af in root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1) {
                if seen_admin_blocks.len() < 4 && seen_admin_blocks.insert(af.block.offset) {
                    if let Some(rows) =
                        cache.get_shard_admin_block(&shard_path, root.compression, af.block, &mut missing)?
                    {
                        locals.extend(rows);
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let mut results: Vec<TxgHit> = Vec::new();
    for e in &ents {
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
                &macros,
                &locals,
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
            let score = 4.5
                + hit.precision_boost * 0.65
                + e.popularity()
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
                shard_id: root.shard_id.clone(),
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
                &macros,
                &locals,
                e.lat,
                e.lon,
                e.parent_admins,
                NO_ADMIN,
            );
            let label = format_address_label(&e.name, &comps);
            let score = 4.0 + e.popularity() * 2.0 + focus_proximity_bias(focus_pt, e.lat, e.lon);
            let hl = compute_highlights(&label, trimmed);
            let (bbox, geometry) = find_admin_bounds(&macros, &locals, e);
            results.push(TxgHit {
                label,
                name: e.name.clone(),
                lat: e.lat,
                lon: e.lon,
                layer: layer_name(e.layer).to_string(),
                match_level: layer_name(e.layer).to_string(),
                confidence: (score / 8.5).clamp(0.30, 0.96),
                score,
                shard_id: root.shard_id.clone(),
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

    results.extend(overlay_hits);
    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    results.truncate(limit);

    Ok(Step::Done(TxgSearchResponse {
        query: prefix.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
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

