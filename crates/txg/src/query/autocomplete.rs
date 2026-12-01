//! Sans-I/O typeahead autocomplete (`step_autocomplete`) with highlight ranges.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use s2rst::s2::CellId;
use texspace_spatial::{Footprint, cover_point};
use texspace_text::{is_bare_street_affix, normalize_attribute, normalize_housenumber, tokenize};

use crate::codec::hn_sort_key;
use crate::format::*;
use super::admin::*;
use super::cache::TxgCache;
use super::house::{
    HouseHit, block_overlaps_ranges, cell_overlaps_ranges, footprint_to_ranges,
    resolve_house_on_street,
};
use super::rank::focus_proximity_bias;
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
                        }
                    })
                    .collect();
                results.sort_by(|a, b| b.score.total_cmp(&a.score));
                results.truncate(limit);
                return Ok(Step::Done(TxgSearchResponse {
                    query: prefix.to_string(),
                    count: results.len(),
                    results,
                    range_stats: cache.take_query_stats(),
                }));
            }
        }
    }

    // Case 2: Street/address prefix inside focused or routed shard!
    let (street_prefix, ctx_prefix) = if leading_hn.is_some() && tokens.len() >= 2 {
        split_street_and_ctx(&tokens[1..])
    } else {
        (normalize_attribute(trimmed), None)
    };
    if street_prefix.len() < 2 {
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

    // Fetch matching `ATTR` prefix block(s) + `ADMIN_MACRO` in parallel.
    let attr_fences = find_str_prefix_fences(&root.attr_fences, &street_prefix, 4);
    let focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 30_000.0, 12));
    let mut matching_attrs: Vec<AttrRow> = Vec::new();
    for f in attr_fences {
        if let Some(rows) = cache.get_shard_attr_block(&shard_path, root.compression, f.block, &mut missing)?
        {
            for r in rows {
                if r.norm.starts_with(&street_prefix) {
                    if let Some(ref ffp) = focus_fp
                        && !r.footprint.overlaps(ffp)
                    {
                        continue;
                    }
                    matching_attrs.push(r);
                }
            }
        }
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
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Gather entity IDs from matched prefix attributes (preferring ones near `focus_pt`).
    let focus_ranges = focus_fp.as_ref().map(footprint_to_ranges);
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

    // Sort by focus proximity + popularity, then fetch ADDR + local ADMIN for top hits.
    ents.sort_by(|a, b| {
        let sa = a.popularity() + focus_proximity_bias(focus_pt, a.lat, a.lon);
        let sb = b.popularity() + focus_proximity_bias(focus_pt, b.lat, b.lon);
        sb.total_cmp(&sa)
    });
    ents.truncate(10);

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
            let Some(hit) = resolve_house_on_street(e, hn, addrs) else {
                continue;
            };
            let (lat, lon, match_level, layer_str, apn, pc, bonus) = match hit {
                HouseHit::Parcel(a) => (
                    a.lat,
                    a.lon,
                    "parcel",
                    "parcel",
                    if a.apn.is_empty() { None } else { Some(a.apn.clone()) },
                    if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                    2.4,
                ),
                HouseHit::Rooftop(a) => (
                    a.lat,
                    a.lon,
                    "rooftop",
                    "address",
                    None,
                    if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                    2.0,
                ),
                HouseHit::Interpolated { lat, lon, postcode } => {
                    (lat, lon, "interpolated", "address", None, postcode, 1.2)
                }
            };
            let mut comps = resolve_txg_admin_hierarchy(&macros, &locals, lat, lon);
            if comps.postcode.is_none() {
                comps.postcode = pc;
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
            let score = 4.5 + bonus + e.popularity() + focus_proximity_bias(focus_pt, lat, lon);
            let hl = compute_highlights(&label, trimmed);
            results.push(TxgHit {
                label,
                name,
                lat,
                lon,
                layer: layer_str.to_string(),
                match_level: match_level.to_string(),
                confidence: (score / 9.5).clamp(0.35, 0.99),
                score,
                shard_id: root.shard_id.clone(),
                housenumber: Some(hn.clone()),
                unit: None,
                apn,
                postcode: comps.postcode.clone(),
                highlights: hl,
                matched_tokens: vec![street_prefix.clone()],
                conflicting_tokens: Vec::new(),
                components: Some(comps),
            });
        } else {
            let comps = resolve_txg_admin_hierarchy(&macros, &locals, e.lat, e.lon);
            let label = format_address_label(&e.name, &comps);
            let score = 4.0 + e.popularity() * 2.0 + focus_proximity_bias(focus_pt, e.lat, e.lon);
            let hl = compute_highlights(&label, trimmed);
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
            });
        }
    }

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

fn compute_highlights(label: &str, query: &str) -> Vec<[usize; 2]> {
    let q_toks: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    if q_toks.is_empty() {
        return Vec::new();
    }
    let lower: Vec<char> = label.to_lowercase().chars().collect();
    let mut spans: Vec<[usize; 2]> = Vec::new();
    for qt in &q_toks {
        let qchars: Vec<char> = qt.chars().collect();
        if qchars.is_empty() || qchars.len() > lower.len() {
            continue;
        }
        for i in 0..=(lower.len() - qchars.len()) {
            let boundary_ok = i == 0 || !lower[i - 1].is_alphanumeric();
            if boundary_ok && lower[i..i + qchars.len()] == qchars[..] {
                spans.push([i, i + qchars.len()]);
                break;
            }
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<[usize; 2]> = Vec::new();
    for sp in spans {
        if let Some(last) = merged.last_mut() {
            if sp[0] <= last[1] + 1 {
                last[1] = last[1].max(sp[1]);
                continue;
            }
        }
        merged.push(sp);
    }
    merged
}

