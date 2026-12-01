//! Sans-I/O forward search (`step_search`), address verification (`step_verify`), and prefetch (`step_prefetch`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use s2rst::s2::CellId;
use strsim::jaro_winkler;
use texspace_spatial::{Footprint, cover_point, haversine_meters};
use texspace_text::{
    decode_full_plus_code, double_metaphone, extract_sub_premise, normalize_attribute,
    parse_direct_coordinate, tokenize,
};
use texspace_text::query_parse::*;

use crate::codec::{BlockRef, hn_sort_key};
use crate::format::*;
use super::admin::*;
use super::cache::TxgCache;
use super::house::*;
use super::rank::*;
use super::router::*;
use super::types::*;

pub fn step_search(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    // Fast-path 1: direct coordinates or Plus Codes (0 Range requests!).
    if let Some((lat, lon)) = parse_direct_coordinate(trimmed)
        .map(|(la, lo, _)| (la, lo))
        .or_else(|| decode_full_plus_code(trimmed))
    {
        let hit = TxgHit {
            label: format!("{lat:.6}, {lon:.6}"),
            name: format!("{lat:.6}, {lon:.6}"),
            lat,
            lon,
            layer: "address".to_string(),
            match_level: "coordinate".to_string(),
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
        };
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 1,
            results: vec![hit],
            range_stats: cache.take_query_stats(),
        }));
    }

    // Tokenize intact (preserves token positions for paren bridging, sub-premise masking, and
    // deferred house-number adjacency matching!).
    let tokens = tokenize(trimmed);
    if tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }
    let sub_premise = extract_sub_premise(trimmed, &tokens);
    let unit_display = sub_premise.as_ref().map(|u| u.display.clone());
    let unit_mask = expand_unit_mask(&tokens, sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0));
    let paren_mask = compute_mid_paren_mask(trimmed, &tokens);
    let spans = build_query_spans(&tokens, unit_mask, paren_mask);
    let query_postcodes = extract_query_postcodes(&tokens, unit_mask);

    // Stage 1: Resolve target shard(s).
    let mut missing: Vec<RangeReq> = Vec::new();
    let target_shards: Vec<(String, Option<u32>)> = match target {
        TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(routed) = route_query_shards(
                router_path,
                &router,
                cache,
                &tokens,
                &spans,
                opts.focus_lat.zip(opts.focus_lon),
                &mut missing,
            )?
            else {
                // Speculative RTT overlap: when the caller supplied a `focus` coordinate and we're
                // already waiting on `router.txg` ATTR blocks, piggyback the enclosing focus shard's
                // root header in the exact same parallel RTT!
                if let Some((fla, flo)) = opts.focus_lat.zip(opts.focus_lon) {
                    if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                        let _ = cache.ensure_shard(&sd.rel_path, Some(sd.shard_root_end), &mut missing);
                    }
                }
                return Ok(Step::NeedRanges(missing));
            };
            routed
        }
    };

    // Stage 2: Load shard root(s) in parallel.
    let mut roots: Vec<(String, ShardRoot)> = Vec::new();
    for (sp, hint) in &target_shards {
        if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
            roots.push((sp.clone(), root));
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 3: Load all candidate `ATTR` leaf blocks + `ADMIN_MACRO` across selected shards in parallel!
    let mut shard_attr_hits: Vec<Vec<MatchedAmr>> = Vec::with_capacity(roots.len());
    let mut shard_macros: Vec<Vec<TxgAdmin>> = Vec::with_capacity(roots.len());
    for (sp, root) in &roots {
        let mut needed_fences: Vec<BlockRef> = Vec::new();
        for sc in &spans {
            for (lk, _, _, _) in &sc.lookups {
                if let Some(f) = find_str_fence(&root.attr_fences, lk) {
                    if !needed_fences.contains(&f.block) {
                        needed_fences.push(f.block);
                    }
                }
            }
        }
        let mut block_map: HashMap<u64, Vec<AttrRow>> = HashMap::new();
        for bref in needed_fences {
            if let Some(rows) =
                cache.get_shard_attr_block(sp, root.compression, bref, &mut missing)?
            {
                block_map.insert(bref.offset, rows);
            }
        }
        let macros = cache
            .get_shard_admin_block(sp, root.compression, root.macro_admin_block, &mut missing)?
            .unwrap_or_default();
        shard_macros.push(macros);

        let mut matched_amrs: Vec<MatchedAmr> = Vec::new();
        if missing.is_empty() {
            let lookup_row = |key: &str| -> Option<AttrRow> {
                let f = find_str_fence(&root.attr_fences, key)?;
                let rows = block_map.get(&f.block.offset)?;
                let idx = rows.binary_search_by(|r| r.norm.as_str().cmp(key)).ok()?;
                Some(rows[idx].clone())
            };
            for sc in &spans {
                if should_skip_attr_span(&tokens, sc.start, sc.len, &sc.raw_norm) {
                    continue;
                }

                let mut matched_primary = false;
                let mut matched_fallback = false;
                let mut seen_norms: Vec<String> = Vec::new();
                for (lk, text_score, is_exact, is_coemit) in &sc.lookups {
                    if !*is_coemit && (matched_primary || matched_fallback) {
                        continue;
                    }
                    if let Some(row) = lookup_row(lk) {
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
            }
        }
        shard_attr_hits.push(matched_amrs);
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 4: Run TEXSPACE S2 CellUnion DFS per shard + materialize entities per AMR (skipping
    // massive macro-admin spilled postings when narrower AMRs already pin the focus!).
    let mut shard_plans: Vec<ShardInterpPlan> = Vec::with_capacity(roots.len());
    for (si, ((sp, root), amrs)) in roots.iter().zip(shard_attr_hits.iter()).enumerate() {
        let mut interps = run_texspace_dfs(amrs, 24);
        if let Some(best_cov) = interps.first().map(|i| i.mask.count_ones()) {
            let min_cov = if best_cov >= 4 {
                best_cov.saturating_sub(2)
            } else if best_cov >= 2 {
                best_cov.saturating_sub(1)
            } else {
                1
            };
            interps.retain(|i| i.mask.count_ones() >= min_cov);
            interps.truncate(10);
        }

        let mut entity_ids: BTreeSet<u32> = BTreeSet::new();
        let mut interp_entities: Vec<(Interp, Vec<Vec<u32>>)> = Vec::new();
        let mut rescue_s2_cells: Vec<u64> = Vec::new();

        for interp in &interps {
            let focus_ranges = footprint_to_ranges(&interp.focus);
            let mut per_amr_vecs: Vec<Vec<u32>> = Vec::with_capacity(interp.amr_indices.len());
            let mut all_loaded = true;
            let has_narrow_amr = interp.amr_indices.len() >= 2
                && interp.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });

            for &ai in &interp.amr_indices {
                let row = &amrs[ai].row;
                let mut hids: BTreeSet<u32> = BTreeSet::new();
                match &row.postings {
                    AttrPostings::Inline(pairs) => {
                        for &(c, hid) in pairs {
                            if cell_overlaps_ranges(c, &focus_ranges) {
                                hids.insert(hid);
                            }
                        }
                    }
                    AttrPostings::Spilled {
                        first_block,
                        block_count,
                    } => {
                        // Skip pulling spilled postings for ultra-broad country/state AMRs when a
                        // narrower street/city/postcode AMR is already in the interpretation (the
                        // S2 footprint intersection already applied its geometric constraint!).
                        let is_ultra_broad =
                            row.entity_count > 4_000 && row.footprint.area_steradians() > 1.0e-3;
                        if !(has_narrow_amr && is_ultra_broad) {
                            let start = *first_block as usize;
                            let end = (start + *block_count as usize).min(root.post_blocks.len());
                            let max_chunks = if row.entity_count <= 4_000 { 8 } else { 3 };
                            let mut fetched_chunks = 0usize;
                            for pb in &root.post_blocks[start..end] {
                                if !block_overlaps_ranges(
                                    pb.first_s2_cell,
                                    pb.last_s2_cell,
                                    &focus_ranges,
                                ) {
                                    continue;
                                }
                                fetched_chunks += 1;
                                if fetched_chunks > max_chunks {
                                    break;
                                }
                                if let Some(pairs) = cache.get_shard_post_block(
                                    sp,
                                    root.compression,
                                    pb.block,
                                    &mut missing,
                                )? {
                                    for (c, hid) in pairs {
                                        if cell_overlaps_ranges(c, &focus_ranges) {
                                            hids.insert(hid);
                                            if hids.len() >= 64 {
                                                break;
                                            }
                                        }
                                    }
                                } else {
                                    all_loaded = false;
                                }
                            }
                        }
                    }
                }
                let vec_hids: Vec<u32> = hids.into_iter().take(48).collect();
                for &hid in &vec_hids {
                    entity_ids.insert(hid);
                }
                per_amr_vecs.push(vec_hids);
            }

            if all_loaded {
                interp_entities.push((interp.clone(), per_amr_vecs));
            }
        }

        // If an unmapped house number + unmatched street words exist inside a compact admin focus,
        // plan a local Hilbert `ENTS` scan for typo/partial street rescue (0 global trigrams!).
        if let Some(top) = interps.first() {
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, top.mask | unit_mask);
            let unmatched_words = tokens
                .iter()
                .enumerate()
                .filter(|&(i, t)| {
                    i < 64
                        && ((top.mask | unit_mask) & (1u64 << i)) == 0
                        && !unmapped_hns.iter().any(|(hi, _)| *hi == i)
                        && !is_zip_plus4_extension(&tokens, i)
                        && t.chars().any(|c| c.is_alphabetic())
                })
                .count();
            if !unmapped_hns.is_empty() && unmatched_words > 0 && top.focus.cells().len() <= 32 {
                rescue_s2_cells = top.focus.cells().to_vec();
            }
        }

        shard_plans.push(ShardInterpPlan {
            shard_idx: si,
            interp_entities,
            entity_ids: entity_ids.into_iter().collect(),
            rescue_s2_cells,
        });
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 5: Load all needed `ENTS` Hilbert blocks (including rescue neighborhood blocks) in parallel!
    let mut shard_entities: Vec<HashMap<u32, TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_rescue_streets: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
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
        let mut rescue_fences: Vec<EntFence> = Vec::new();
        for &cell in plan.rescue_s2_cells.iter().take(12) {
            let cid = CellId(cell);
            let rmin = cid.range_min().0;
            let rmax = cid.range_max().0;
            for ef in root.find_ent_blocks_for_s2_range(rmin, rmax, 4) {
                if rescue_fences.len() < 10
                    && !rescue_fences
                        .iter()
                        .any(|x| x.block.offset == ef.block.offset)
                {
                    rescue_fences.push(ef);
                }
            }
        }
        for ef in &rescue_fences {
            if !needed_ent_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset)
            {
                needed_ent_fences.push(*ef);
            }
        }

        let mut ent_map: HashMap<u32, TxgEntity> = HashMap::new();
        let mut rescue_streets: Vec<TxgEntity> = Vec::new();
        for ef in needed_ent_fences {
            let is_rescue = rescue_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset);
            if let Some(ents) =
                cache.get_shard_ent_block(sp, root.compression, ef, &mut missing)?
            {
                for e in ents {
                    if is_rescue && e.layer == LAYER_STREET {
                        rescue_streets.push(e.clone());
                    }
                    if plan.entity_ids.binary_search(&e.hilbert_id).is_ok() {
                        ent_map.insert(e.hilbert_id, e);
                    }
                }
            }
        }
        shard_entities.push(ent_map);
        shard_rescue_streets.push(rescue_streets);
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let global_query_zip_mask = compute_global_zip_mask(&tokens, unit_mask, &shard_attr_hits);

    // Stage 6: Plan ALL `(street_hid, hn_key)` ADDR lookups + local ADMIN blocks across shards in 1 RTT!
    let mut addr_lookups: BTreeSet<(usize, u32, u64)> = BTreeSet::new();
    let mut rescued_streets_by_shard: Vec<Vec<RescuedStreet>> = vec![Vec::new(); roots.len()];

    for (si, plan) in shard_plans.iter().enumerate() {
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let mut shard_street_budget = 0usize;

        for (interp, per_amr_hids) in &plan.interp_entities {
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, interp.mask | unit_mask);
            if unmapped_hns.is_empty() {
                continue;
            }
            let (anchor, _) = compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[amr_idx];
                let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                    *idx < amr.start
                        && is_house_number_adjacent(&tokens, *idx, amr.start, amr.len)
                        && lh.len() <= 5
                        && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                });
                let mut adj_hn_keys: Vec<u64> = Vec::new();
                for (tok_idx, hn) in &unmapped_hns {
                    if !is_house_number_adjacent(&tokens, *tok_idx, amr.start, amr.len) {
                        continue;
                    }
                    // Never hijack a trailing postal code (`93400`, `60220`) as a house number!
                    if *tok_idx >= amr.start + amr.len
                        && *tok_idx < 64
                        && (global_query_zip_mask & (1u64 << *tok_idx)) != 0
                        && (has_leading_hn || hn.len() >= 5)
                    {
                        continue;
                    }
                    for cand in collect_street_hn_candidates(
                        &tokens,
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
                    });
                }
                for st in street_segs.into_iter().take(16) {
                    if shard_street_budget >= 64 {
                        break;
                    }
                    shard_street_budget += 1;
                    for &k in adj_hn_keys.iter().take(3) {
                        addr_lookups.insert((si, st.hilbert_id, k));
                    }
                }
            }
        }

        if !shard_rescue_streets[si].is_empty() {
            let rescued = find_rescued_streets(
                &tokens,
                unit_mask,
                global_query_zip_mask,
                plan,
                amrs,
                ent_map,
                &shard_rescue_streets[si],
            );
            for (st, hn_str, _, _) in &rescued {
                if st.flags & ENT_FLAG_HAS_ADDRS != 0 {
                    addr_lookups.insert((si, st.hilbert_id, hn_sort_key(hn_str)));
                }
            }
            rescued_streets_by_shard[si] = rescued;
        }
    }

    // Fetch `ADDR` blocks + local `ADMIN` blocks in parallel!
    let mut addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>> = HashMap::new();
    let mut seen_addr_blocks: HashSet<(usize, u64)> = HashSet::new();
    for &(si, street_hid, hn_key) in &addr_lookups {
        let (sp, root) = &roots[si];
        let fences = root.find_addr_blocks(street_hid, Some(hn_key), 2);
        for af in fences {
            if !seen_addr_blocks.insert((si, af.block.offset)) {
                continue;
            }
            if let Some(rows) =
                cache.get_shard_addr_block(sp, root.compression, af.block, &mut missing)?
            {
                for a in rows {
                    addr_by_street
                        .entry((si, a.street_hilbert_id))
                        .or_default()
                        .push(a);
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
                cache.get_shard_admin_block(sp, root.compression, af.block, &mut missing)?
            {
                admin_locals_by_shard[si].extend(rows);
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 7: Score, resolve pooled rooftops/parcels/interpolations, enrich labels, and rank!
    let meaningful_count = count_meaningful_tokens(&tokens, unit_mask).max(1) as f64;
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let mut candidates: Vec<TxgHit> = Vec::new();

    for (si, plan) in shard_plans.iter().enumerate() {
        let (_, root) = &roots[si];
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let macros = &shard_macros[si];
        let locals = &admin_locals_by_shard[si];

        let query_zip_mask = global_query_zip_mask;

        for (interp, per_amr_hids) in &plan.interp_entities {
            let entities_per_amr: Vec<Vec<&TxgEntity>> = per_amr_hids
                .iter()
                .map(|hids| hids.iter().filter_map(|hid| ent_map.get(hid)).collect())
                .collect();
            let all_matched_ents: Vec<&TxgEntity> = entities_per_amr
                .iter()
                .flat_map(|g| g.iter().copied())
                .collect();
            if all_matched_ents.is_empty() {
                continue;
            }

            let (anchor_center, fine_unit_center) =
                compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, interp.mask | unit_mask);

            let matched_toks: Vec<String> = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].row.norm.clone())
                .collect();
            let avg_text_score: f64 = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].text_score)
                .sum::<f64>()
                / (interp.amr_indices.len().max(1) as f64);

            let non_broad_amrs = entities_per_amr
                .iter()
                .filter(|g| {
                    g.iter().any(|e| {
                        !matches!(e.layer, LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY)
                    })
                })
                .count();
            let base_cov_ratio = (interp.mask.count_ones() as f64) / meaningful_count;
            let dropped_zip_penalty = if query_zip_mask != 0
                && (interp.mask & query_zip_mask) == 0
                && (non_broad_amrs <= 1 || base_cov_ratio < 0.65)
            {
                2.8
            } else {
                0.0
            };
            let compactness = (1.0 / interp.focus_area_sr.max(1e-11).sqrt())
                .ln()
                .clamp(0.0, 12.0)
                / 12.0;

            let mut emitted_address = false;

            // 1. Address resolution across street AMR groups when adjacent house number(s) exist!
            if !unmapped_hns.is_empty() {
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    let amr = &amrs[amr_idx];
                    let (q_dir, dir_outside) =
                        extract_query_directional(&tokens, amr.start, amr.len);

                    // Group sibling street segments by normalized street name (retaining E/W/N/S!).
                    let mut buckets: BTreeMap<String, Vec<&TxgEntity>> = BTreeMap::new();
                    for &e in group {
                        if e.layer == LAYER_STREET {
                            buckets
                                .entry(normalize_attribute(&e.name))
                                .or_default()
                                .push(e);
                        }
                    }
                    if buckets.is_empty() {
                        continue;
                    }

                    let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                        *idx < amr.start
                            && is_house_number_adjacent(&tokens, *idx, amr.start, amr.len)
                            && lh.len() <= 5
                            && (*idx >= 64 || (query_zip_mask & (1u64 << *idx)) == 0)
                    });

                    for (tok_idx, hn) in &unmapped_hns {
                        if !is_house_number_adjacent(&tokens, *tok_idx, amr.start, amr.len) {
                            continue;
                        }
                        if *tok_idx >= amr.start + amr.len
                            && *tok_idx < 64
                            && (query_zip_mask & (1u64 << *tok_idx)) != 0
                            && (has_leading_hn || hn.len() >= 5)
                        {
                            continue;
                        }
                        let (eff_hn, unit_extra) =
                            effective_housenumber_for_street(&tokens, *tok_idx, hn, amr.start);
                        let range_opt =
                            parse_adjacent_house_range(&tokens, *tok_idx, amr.start, 200);
                        let hn_cands = collect_street_hn_candidates(
                            &tokens,
                            *tok_idx,
                            hn,
                            amr.start,
                            interp.mask | unit_mask,
                        );
                        let mut extra_mask = if *tok_idx < 64 { 1u64 << *tok_idx } else { 0 };
                        if unit_extra > 0 && (*tok_idx + 1) < 64 {
                            extra_mask |= 1u64 << (*tok_idx + 1);
                        }
                        if let Some((_, _, end_idx)) = &range_opt {
                            if *end_idx < 64 {
                                extra_mask |= 1u64 << *end_idx;
                            }
                        }
                        if let Some((_, prev_idx)) = try_hyphenated_zone_prefix(
                            &tokens,
                            *tok_idx,
                            &eff_hn,
                            interp.mask | unit_mask,
                        ) {
                            if prev_idx < 64 {
                                extra_mask |= 1u64 << prev_idx;
                            }
                        }

                        for (street_norm, mut segs) in buckets.iter().map(|(k, v)| (k, v.clone())) {
                            if let Some((ala, alo)) = anchor_center {
                                segs.sort_by(|a, b| {
                                    haversine_meters(a.lat, a.lon, ala, alo)
                                        .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                                });
                            }
                            segs.truncate(16);

                            let street_dir = extract_street_directional(street_norm);
                            let dir_adj = directional_concordance_adjust(q_dir, street_dir);
                            let mut full_mask = interp.mask | extra_mask;
                            if dir_outside && q_dir.is_some() && q_dir == street_dir {
                                if amr.start > 0 && (amr.start - 1) < 64 {
                                    full_mask |= 1u64 << (amr.start - 1);
                                }
                                let end = amr.start + amr.len;
                                if end < tokens.len()
                                    && end < 64
                                    && canonical_dir_str(&tokens[end]) == street_dir
                                {
                                    full_mask |= 1u64 << end;
                                }
                            }

                            // Pool loaded ADDR rows across all sibling segments of this street!
                            let mut pooled_addrs: Vec<&TxgAddr> = Vec::new();
                            for st in &segs {
                                if let Some(list) = addr_by_street.get(&(si, st.hilbert_id)) {
                                    pooled_addrs.extend(list.iter());
                                }
                            }

                            let display_hn = range_opt
                                .as_ref()
                                .map(|(r, _, _)| r.as_str())
                                .unwrap_or(eff_hn.as_str());
                            let primary_st = segs[0];
                            let hit = unpack_house_hit(
                                resolve_house_pooled(
                                    &segs,
                                    &hn_cands,
                                    &pooled_addrs,
                                    &query_postcodes,
                                    anchor_center,
                                    fine_unit_center,
                                ),
                                &segs,
                                anchor_center,
                                fine_unit_center,
                                false,
                            );

                            let (mut comps, locality_is_pip) = resolve_txg_admin_hierarchy_inner(
                                macros,
                                locals,
                                hit.lat,
                                hit.lon,
                                hit.postcode.as_deref(),
                            );
                            if hit.postcode.is_some() {
                                comps.postcode = hit.postcode.clone();
                            }
                            enrich_components_from_matched_ex(
                                &mut comps,
                                &all_matched_ents,
                                locality_is_pip,
                                hit.lat,
                                hit.lon,
                            );
                            let pc_adj = postcode_score_adjust(
                                hit.postcode.as_deref(),
                                comps.postcode.as_deref(),
                                &query_postcodes,
                            );
                            let fine_unit_adj =
                                fine_unit_proximity_adjust(fine_unit_center, hit.lat, hit.lon);
                            let admin_agree = admin_agreement_bonus(&all_matched_ents, &comps);
                            let anchor_bonus =
                                anchor_proximity_bonus(anchor_center, hit.lat, hit.lon, 1.8, 2.5);

                            comps.housenumber = Some(display_hn.to_string());
                            comps.street = Some(primary_st.name.clone());
                            comps.unit = unit_display.clone();

                            let coverage =
                                (full_mask.count_ones() as f64).min(meaningful_count) / meaningful_count;
                            let conflicting_toks =
                                collect_conflicting_tokens(&tokens, full_mask, unit_mask);
                            let name = format!("{display_hn} {}", primary_st.name);
                            let label = format_address_label(&name, &comps);
                            let (score, confidence) = score_candidate(&ScoreInputs {
                                coverage,
                                idf_sum: interp.idf_sum,
                                compactness,
                                entity_prior: primary_st.popularity() * 0.45,
                                precision_boost: hit.precision_boost,
                                admin_agree,
                                anchor_bonus,
                                postcode_adj: pc_adj,
                                fine_unit_adj,
                                dir_adj,
                                avg_text_score,
                                focus_bias: focus_proximity_bias(focus_pt, hit.lat, hit.lon),
                                dropped_zip_penalty,
                                conflicting_count: conflicting_toks.len(),
                                conf_divisor: 12.8,
                                conf_min: 0.15,
                                conf_max: 0.99,
                            });

                            candidates.push(TxgHit {
                                label,
                                name,
                                lat: hit.lat,
                                lon: hit.lon,
                                layer: hit.layer.to_string(),
                                match_level: hit.match_level.to_string(),
                                confidence,
                                score,
                                shard_id: root.shard_id.clone(),
                                housenumber: Some(display_hn.to_string()),
                                unit: unit_display.clone(),
                                apn: hit.apn,
                                postcode: comps.postcode.clone(),
                                highlights: Vec::new(),
                                matched_tokens: matched_toks.clone(),
                                conflicting_tokens: conflicting_toks,
                                components: Some(comps),
                            });
                            emitted_address = true;
                        }
                    }
                }
            }

            // 2. Non-address / POI / station / street / admin candidate emission.
            if !emitted_address {
                let mut scored_ents: Vec<(&TxgEntity, f64)> = Vec::new();
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    let amr = &amrs[amr_idx];
                    let amr_norm = &amr.row.norm;
                    let amr_rarity = amr.row.idf();
                    for &e in group {
                        let en = normalize_attribute(&e.name);
                        let exact_name = if en == *amr_norm {
                            1.8
                        } else if en.starts_with(amr_norm.as_str()) {
                            0.8
                        } else {
                            0.0
                        };
                        let spec = (layer_specificity_rank(e.layer) as f64) * 0.35;
                        let fine_pc_boost =
                            if e.layer == LAYER_POSTALCODE && is_fine_unit_postcode(amr_norm) {
                                2.2
                            } else if e.layer == LAYER_POSTALCODE {
                                0.8
                            } else {
                                0.0
                            };
                        let anchor_b = anchor_proximity_bonus(anchor_center, e.lat, e.lon, 1.4, 3.0);
                        let s = spec
                            + fine_pc_boost
                            + exact_name
                            + (amr_rarity / 8.0).min(1.6)
                            + (amr.len as f64).min(4.0) * 0.35
                            + e.popularity() * 1.1
                            + anchor_b;
                        scored_ents.push((e, s));
                    }
                }
                scored_ents.sort_by(|a, b| b.1.total_cmp(&a.1));
                for (primary, ent_bonus) in scored_ents.into_iter().take(3) {
                    let (lat, lon) = if primary.layer == LAYER_STREET {
                        snap_street_to_anchor(&[primary], anchor_center, fine_unit_center)
                    } else {
                        (primary.lat, primary.lon)
                    };
                    let (mut comps, locality_is_pip) =
                        resolve_txg_admin_hierarchy_inner(macros, locals, lat, lon, None);
                    enrich_components_from_matched_ex(
                        &mut comps,
                        &all_matched_ents,
                        locality_is_pip,
                        lat,
                        lon,
                    );
                    if primary.layer == LAYER_STREET {
                        comps.street = Some(primary.name.clone());
                    } else if primary.layer == LAYER_LOCALITY && comps.locality.is_none() {
                        comps.locality = Some(primary.name.clone());
                    } else if primary.layer == LAYER_POSTALCODE && comps.postcode.is_none() {
                        comps.postcode = Some(primary.name.clone());
                    }
                    let conflicting_toks =
                        collect_conflicting_tokens(&tokens, interp.mask, unit_mask);
                    let coverage =
                        (interp.mask.count_ones() as f64).min(meaningful_count) / meaningful_count;
                    let label = format_address_label(&primary.name, &comps);
                    let (score, confidence) = score_candidate(&ScoreInputs {
                        coverage,
                        idf_sum: interp.idf_sum,
                        compactness: compactness * (0.5 / 0.55),
                        entity_prior: ent_bonus * 0.45,
                        precision_boost: 0.0,
                        admin_agree: 0.0,
                        anchor_bonus: 0.0,
                        postcode_adj: 0.0,
                        fine_unit_adj: 0.0,
                        dir_adj: 0.0,
                        avg_text_score,
                        focus_bias: focus_proximity_bias(focus_pt, lat, lon),
                        dropped_zip_penalty,
                        conflicting_count: conflicting_toks.len(),
                        conf_divisor: 11.0,
                        conf_min: 0.12,
                        conf_max: 0.96,
                    });
                    candidates.push(TxgHit {
                        label,
                        name: primary.name.clone(),
                        lat,
                        lon,
                        layer: layer_name(primary.layer).to_string(),
                        match_level: layer_name(primary.layer).to_string(),
                        confidence,
                        score,
                        shard_id: root.shard_id.clone(),
                        housenumber: None,
                        unit: unit_display.clone(),
                        apn: None,
                        postcode: comps.postcode.clone(),
                        highlights: Vec::new(),
                        matched_tokens: matched_toks.clone(),
                        conflicting_tokens: conflicting_toks,
                        components: Some(comps),
                    });
                }
            }
        }

        // 3. Locally rescued fuzzy street hits (same unified unpacker & postcode scorer!).
        for (st, hn, sim, rescue_anchor) in &rescued_streets_by_shard[si] {
            let addrs: Vec<&TxgAddr> = addr_by_street
                .get(&(si, st.hilbert_id))
                .map(|v| v.iter().collect())
                .unwrap_or_default();
            let hn_cands = vec![hn.clone()];
            let hit = unpack_house_hit(
                resolve_house_pooled(&[st], &hn_cands, &addrs, &query_postcodes, *rescue_anchor, None),
                &[st],
                *rescue_anchor,
                None,
                true,
            );
            let mut comps =
                resolve_txg_admin_hierarchy_inner(macros, locals, hit.lat, hit.lon, hit.postcode.as_deref()).0;
            if hit.postcode.is_some() {
                comps.postcode = hit.postcode.clone();
            }
            let pc_adj =
                postcode_score_adjust(hit.postcode.as_deref(), comps.postcode.as_deref(), &query_postcodes);
            comps.housenumber = Some(hn.clone());
            comps.street = Some(st.name.clone());
            comps.unit = unit_display.clone();
            let name = format!("{hn} {}", st.name);
            let label = format_address_label(&name, &comps);
            let anchor_b = anchor_proximity_bonus(*rescue_anchor, hit.lat, hit.lon, 1.6, 2.5);
            let raw = 5.2
                + sim * 3.0
                + hit.precision_boost
                + pc_adj
                + anchor_b
                + focus_proximity_bias(focus_pt, hit.lat, hit.lon);
            let conf = (raw / 11.2).clamp(0.35, 0.95);
            candidates.push(TxgHit {
                label,
                name,
                lat: hit.lat,
                lon: hit.lon,
                layer: hit.layer.to_string(),
                match_level: hit.match_level.to_string(),
                confidence: (conf * 1000.0).round() / 1000.0,
                score: (raw * 1000.0).round() / 1000.0,
                shard_id: root.shard_id.clone(),
                housenumber: Some(hn.clone()),
                unit: unit_display.clone(),
                apn: hit.apn,
                postcode: comps.postcode.clone(),
                highlights: Vec::new(),
                matched_tokens: vec![normalize_attribute(&st.name)],
                conflicting_tokens: Vec::new(),
                components: Some(comps),
            });
        }
    }

    let results = dedup_ranked_hits(candidates, limit);

    Ok(Step::Done(TxgSearchResponse {
        query: query.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

pub fn step_verify(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgVerifyResponse>> {
    let mut s_opts = opts.clone();
    s_opts.limit = s_opts.limit.max(5);
    let resp = match step_search(target, cache, query, &s_opts)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(r) => r,
    };
    let Some(top) = resp.results.first() else {
        return Ok(Step::Done(TxgVerifyResponse {
            query: query.to_string(),
            verified: false,
            deliverable: false,
            status: "unverified".to_string(),
            precision: "none".to_string(),
            confidence: 0.0,
            label: None,
            lat: None,
            lon: None,
            apn: None,
            components: TxgComponents::default(),
            formatted_lines: Vec::new(),
            corrections: Vec::new(),
            conflicting_tokens: Vec::new(),
            alternatives: Vec::new(),
            range_stats: resp.range_stats,
        }));
    };

    let (status, deliverable) = match top.match_level.as_str() {
        "parcel" => ("verified_parcel", true),
        "rooftop" => ("verified_rooftop", true),
        "interpolated" => ("verified_interpolated", true),
        "street" => ("street_only", false),
        "postalcode" => ("postcode_only", false),
        "locality" | "macrohood" | "neighbourhood" => ("locality_only", false),
        _ => ("unverified", false),
    };
    let comps = top.components.clone().unwrap_or_default();
    let mut corrections: Vec<String> = Vec::new();
    if top.unit.is_some() {
        corrections.push("extracted_unit".to_string());
    }
    if !top.conflicting_tokens.is_empty() {
        corrections.push("ignored_conflicting_tokens".to_string());
        if let Some(ref loc) = comps.locality {
            if !query.to_lowercase().contains(&loc.to_lowercase()) {
                corrections.push("corrected_city".to_string());
            }
        }
    }
    let formatted_lines = format_postal_lines(&comps, &top.name);

    Ok(Step::Done(TxgVerifyResponse {
        query: query.to_string(),
        verified: deliverable && top.confidence >= 0.60,
        deliverable,
        status: status.to_string(),
        precision: top.match_level.clone(),
        confidence: top.confidence,
        label: Some(top.label.clone()),
        lat: Some(top.lat),
        lon: Some(top.lon),
        apn: top.apn.clone(),
        components: comps,
        formatted_lines,
        corrections,
        conflicting_tokens: top.conflicting_tokens.clone(),
        alternatives: resp.results.into_iter().skip(1).collect(),
        range_stats: resp.range_stats,
    }))
}

/// Pre-warm `router.txg` root (and optionally the regional shard root + `ADMIN_MACRO` for `(lat, lon)`)
/// on page load or map mount so the user's very first query runs in 1–4 RTTs instead of 6–7!
pub fn step_prefetch(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: Option<f64>,
    lon: Option<f64>,
) -> Result<Step<TxgPrefetchResponse>> {
    let mut missing: Vec<RangeReq> = Vec::new();
    match target {
        TxgTarget::SingleShard { shard_path } => {
            let Some(root) = cache.ensure_shard(shard_path, None, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_block(
                shard_path,
                root.compression,
                root.macro_admin_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: false,
                shard_id: Some(root.shard_id),
                shard_path: Some(shard_path.clone()),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some((la, lo)) = lat.zip(lon) else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let Some(sd) = pick_shard_for_point(&router.shards, la, lo) else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let sp = sd.rel_path.clone();
            let Some(root) = cache.ensure_shard(&sp, Some(sd.shard_root_end), &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_block(
                &sp,
                root.compression,
                root.macro_admin_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: true,
                shard_id: Some(root.shard_id),
                shard_path: Some(sp),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
    }
}

type RescuedStreet = (TxgEntity, String, f64, Option<(f64, f64)>);

fn expand_unit_mask(tokens: &[String], mut unit_mask: u64) -> u64 {
    for i in 0..tokens.len().min(63) {
        if (unit_mask & (1u64 << i)) == 0
            && is_unit_designator(&tokens[i])
            && tokens.get(i + 1).is_some_and(|n| {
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

fn compute_global_zip_mask(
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
    let Some((top_interp, top_per_amr)) = plan.interp_entities.first() else {
        return Vec::new();
    };
    let top_mask = top_interp.mask;
    let (top_anchor, _) = compute_interp_anchor(top_interp, top_per_amr, amrs, ent_map);
    let unmapped_hns = extract_unmapped_house_numbers(tokens, top_mask | unit_mask);
    let Some((hn_i, hn_str)) = unmapped_hns
        .iter()
        .find(|(idx, _)| *idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
    else {
        return Vec::new();
    };

    let blocked = top_mask | unit_mask | global_query_zip_mask;
    let mut after = Vec::new();
    for j in (*hn_i + 1)..tokens.len().min(*hn_i + 6) {
        if (j < 64 && (blocked & (1u64 << j)) != 0)
            || is_zip_plus4_extension(tokens, j)
            || is_house_number_prefix(tokens, j)
        {
            break;
        }
        after.push(tokens[j].clone());
    }
    let mut before = Vec::new();
    if *hn_i > 0 {
        let mut j = *hn_i - 1;
        loop {
            if (j < 64 && (blocked & (1u64 << j)) != 0) || is_zip_plus4_extension(tokens, j) {
                break;
            }
            before.push(tokens[j].clone());
            if j == 0 || before.len() >= 5 {
                break;
            }
            j -= 1;
        }
        before.reverse();
    }
    let has_word = |v: &[String]| v.iter().any(|t| t.len() >= 3 && t.chars().any(|c| c.is_alphabetic()));
    let street_toks = if has_word(&after) {
        after
    } else if has_word(&before) {
        before
    } else {
        return Vec::new();
    };

    let q_dir = street_toks
        .first()
        .and_then(|t| canonical_dir_str(t))
        .or_else(|| street_toks.last().and_then(|t| canonical_dir_str(t)));
    let target_street = normalize_attribute(&street_toks.join(" "));
    let target_phon = double_metaphone(&target_street);

    let mut scored: Vec<RescuedStreet> = Vec::new();
    for st in rescue_candidates {
        let sn = normalize_attribute(&st.name);
        let mut eff = score_local_street_rescue(&street_toks, &sn, q_dir);
        if eff < 0.80
            && street_toks.len() >= 2
            && !target_phon.0.is_empty()
            && double_metaphone(&sn).0 == target_phon.0
            && jaro_winkler(&target_street, &sn) >= 0.78
        {
            eff = eff.max(0.84);
        }
        if eff >= 0.80 {
            let dist_pen = top_anchor
                .map(|(ala, alo)| {
                    let d_km = haversine_meters(ala, alo, st.lat, st.lon) / 1000.0;
                    if d_km > 8.0 { -0.15 } else { 0.03 / (1.0 + d_km / 2.0) }
                })
                .unwrap_or(0.0);
            scored.push((st.clone(), hn_str.clone(), eff + dist_pen, top_anchor));
        }
    }
    scored.sort_by(|a, b| b.2.total_cmp(&a.2));
    scored.truncate(6);
    scored
}

