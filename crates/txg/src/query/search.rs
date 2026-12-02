//! Sans-I/O forward search (`step_search`) orchestrating range-fetch stages and GBDT ranking.

use std::collections::BTreeMap;

use anyhow::Result;
use texspace_spatial::{geometry_to_compact_geojson, haversine_meters, parse_direct_location};
use texspace_text::{extract_sub_premise, normalize_attribute, tokenize};
use texspace_text::query_parse::*;

use crate::codec::NO_ADMIN;
use crate::format::*;
use crate::overlay::collect_overlay_search_hits;
use super::admin::*;
use super::cache::TxgCache;
use super::fuzzy::{damerau_levenshtein_bounded, is_fuzzy_eligible};
use super::house::*;
use super::rank::*;
use super::router::*;
use super::search_stages::*;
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

    // Fast-path 1: direct coordinates, S2/H3 cells, Slippy tiles, quadkeys, geohashes, Plus Codes,
    // DMS/DDM, WKT, `geo:` URIs, and map URLs (0 Range requests!).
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

    // Stage 1: Resolve target shard(s) + collect mounted overlay hits in parallel!
    let mut missing: Vec<RangeReq> = Vec::new();
    let overlay_hits = collect_overlay_search_hits(cache, trimmed, opts, false, &mut missing)?;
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
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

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


    // Stage 3: Load candidate ATTR blocks + ADMIN_MACRO across selected shards in parallel.
    let AttrMacroStage { shard_attr_hits, shard_macros } =
        stage_load_attrs_and_macros(&roots, &tokens, &spans, cache, &mut missing)?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 4: Run TEXSPACE S2 CellUnion DFS + materialize posting entity IDs per shard.
    let shard_plans =
        stage_plan_interps(&roots, &shard_attr_hits, &tokens, unit_mask, cache, &mut missing)?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 5: Load all needed ENTS Hilbert blocks (including rescue neighborhoods) in parallel.
    let EntityStage { shard_entities, shard_rescue_streets } =
        stage_load_entities(&roots, &shard_plans, cache, &mut missing)?;
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let global_query_zip_mask = compute_global_zip_mask(&tokens, unit_mask, &shard_attr_hits);

    // Stage 6: Plan and load all ADDR + local ADMIN blocks in 1 parallel RTT.
    let is_intersection_query = has_intersection_connector(trimmed, &tokens);
    let AddrAndLocalStage {
        addr_by_street,
        admin_locals_by_shard,
        rescued_streets_by_shard,
    } = stage_load_addrs_and_locals(
        &roots,
        &shard_plans,
        &shard_entities,
        &shard_attr_hits,
        &shard_rescue_streets,
        &tokens,
        unit_mask,
        global_query_zip_mask,
        is_intersection_query,
        cache,
        &mut missing,
    )?;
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
            let min_text_score: f64 = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].text_score)
                .fold(1.0_f64, f64::min);
            let exact_amr_ratio: f64 = (interp
                .amr_indices
                .iter()
                .filter(|&&ai| amrs[ai].exact)
                .count() as f64)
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

            // 0. Exact geometric cross-street intersection (`"Market St & 4th St, San Francisco"`,
            //    `"Rue Sainte-Catherine & Rue Peel, Montreal"`, `"Broadway & W 42nd St, New York"`).
            if unmapped_hns.is_empty() && is_intersection_query {
                let street_groups: Vec<(usize, Vec<&TxgEntity>)> = interp
                    .amr_indices
                    .iter()
                    .zip(entities_per_amr.iter())
                    .filter_map(|(&ai, group)| {
                        let streets: Vec<&TxgEntity> = group
                            .iter()
                            .copied()
                            .filter(|e| e.layer == LAYER_STREET)
                            .collect();
                        (!streets.is_empty()).then_some((ai, streets))
                    })
                    .collect();
                let mut ix_cands: Vec<(&TxgEntity, &TxgEntity, f64, f64, f64)> = Vec::new();
                for i in 0..street_groups.len() {
                    for j in (i + 1)..street_groups.len() {
                        collect_txg_street_intersections(
                            si,
                            &street_groups[i].1,
                            &street_groups[j].1,
                            &addr_by_street,
                            &mut ix_cands,
                        );
                    }
                }
                ix_cands.sort_by(|a, b| {
                    let da = anchor_center
                        .map(|(ala, alo)| haversine_meters(a.2, a.3, ala, alo) / 1000.0)
                        .unwrap_or(0.0);
                    let db = anchor_center
                        .map(|(ala, alo)| haversine_meters(b.2, b.3, ala, alo) / 1000.0)
                        .unwrap_or(0.0);
                    (da + a.4 / 200.0).total_cmp(&(db + b.4 / 200.0))
                });
                for (s1, s2, ix_lat, ix_lon, dist_m) in ix_cands.into_iter().take(6) {
                    if dist_m > 110.0 {
                        continue;
                    }
                    let mut comps = resolve_txg_admin_for_entity(
                        macros,
                        locals,
                        ix_lat,
                        ix_lon,
                        s1.parent_admins,
                        NO_ADMIN,
                    );
                    let admin_agree = admin_agreement_bonus(&all_matched_ents, &comps);
                    enrich_components_from_matched(&mut comps, &all_matched_ents);
                    let name = format!("{} & {}", s1.name, s2.name);
                    comps.street = Some(name.clone());
                    let label = format_address_label(&name, &comps);
                    let conflicting_toks =
                        collect_conflicting_tokens(&tokens, interp.mask, unit_mask);
                    let coverage = (interp.mask.count_ones() as f64).min(meaningful_count)
                        / meaningful_count;
                    let anchor_b =
                        anchor_proximity_bonus(anchor_center, ix_lat, ix_lon, 1.6, 3.0);
                    let pc_adj = postcode_score_adjust(
                        None,
                        comps.postcode.as_deref(),
                        &query_postcodes,
                    );
                    let (score, confidence) = score_candidate(&ScoreInputs {
                        coverage,
                        idf_sum: interp.idf_sum,
                        compactness,
                        entity_prior: 1.4,
                        precision_boost: if dist_m <= 50.0 { 3.2 } else { 2.7 },
                        admin_agree,
                        anchor_bonus: anchor_b,
                        postcode_adj: pc_adj,
                        fine_unit_adj: 0.0,
                        dir_adj: 0.0,
                        avg_text_score,
                        min_text_score,
                        exact_amr_ratio,
                        focus_bias: focus_proximity_bias(focus_pt, ix_lat, ix_lon),
                        dropped_zip_penalty,
                        conflicting_count: conflicting_toks.len(),
                        match_level: "intersection",
                        specificity: 0.96,
                        popularity: s1.popularity().max(s2.popularity()),
                        num_amrs: interp.amr_indices.len(),
                        is_rescued: false,
                        is_overture: false,
                        has_unmapped_hn: false,
                    });
                    candidates.push(TxgHit {
                        label,
                        name,
                        lat: ix_lat,
                        lon: ix_lon,
                        layer: "street".to_string(),
                        match_level: "intersection".to_string(),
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
                        bbox: None,
                        polygon: None,
                        geometry: None,
                        zoom: Some(16.0),
                        properties: None,
                    });
                    emitted_address = true;
                }
            }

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
                            // Select the sibling segment actually owning the winning rooftop/interpolated
                            // point so `parent_admins` and canonical street name never leak from a same-named
                            // street in a different city within the same shard!
                            let primary_st = segs
                                .iter()
                                .copied()
                                .min_by(|a, b| {
                                    let da = (a.lat - hit.lat).powi(2) + (a.lon - hit.lon).powi(2);
                                    let db = (b.lat - hit.lat).powi(2) + (b.lon - hit.lon).powi(2);
                                    da.total_cmp(&db)
                                })
                                .unwrap_or(segs[0]);

                            let mut comps = resolve_txg_admin_for_entity(
                                macros,
                                locals,
                                hit.lat,
                                hit.lon,
                                primary_st.parent_admins,
                                hit.locality_override,
                            );
                            if hit.postcode.is_some() {
                                comps.postcode = hit.postcode.clone();
                            }
                            enrich_components_from_matched(&mut comps, &all_matched_ents);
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
                                min_text_score,
                                exact_amr_ratio,
                                focus_bias: focus_proximity_bias(focus_pt, hit.lat, hit.lon),
                                dropped_zip_penalty,
                                conflicting_count: conflicting_toks.len(),
                                match_level: hit.match_level,
                                specificity: if hit.match_level == "parcel" { 1.02 } else { 1.00 },
                                popularity: primary_st.popularity(),
                                num_amrs: interp.amr_indices.len(),
                                is_rescued: false,
                                is_overture: false,
                                has_unmapped_hn: false,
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
                                bbox: None,
                                polygon: None,
                                geometry: None,
                                zoom: None,
                                properties: None,
                            });
                            emitted_address = true;
                        }
                    }
                }
            }

            // 2. Non-address / POI / station / street / admin candidate emission.
            if !emitted_address {
                let is_iata_query = tokens.len() == 1
                    && tokens[0].len() == 3
                    && tokens[0].bytes().all(|b| b.is_ascii_alphabetic());
                let query_is_ascii = tokens.iter().all(|t| t.is_ascii());
                let is_standalone_bare_place = interp.amr_indices.len() == 1
                    && unmapped_hns.is_empty()
                    && !is_iata_query
                    && !attr_has_street_suffix(&amrs[interp.amr_indices[0]].row.norm);
                let mut scored_ents: Vec<(&TxgEntity, f64)> = Vec::new();
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    let amr = &amrs[amr_idx];
                    let amr_norm = &amr.row.norm;
                    let amr_rarity = amr.row.idf();
                    for &e in group {
                        let en = normalize_attribute(&e.name);
                        let name_has_non_latin = e.name.chars().any(|c| {
                            !c.is_ascii()
                                && !('\u{00C0}'..='\u{024F}').contains(&c)
                                && !('\u{1E00}'..='\u{1EFF}').contains(&c)
                        });
                        let same_script = !(query_is_ascii && name_has_non_latin);
                        let is_airport = e.layer == LAYER_LANDMARK && {
                            let nl = e.name.to_lowercase();
                            nl.contains("airport")
                                || nl.contains("aéroport")
                                || nl.contains("aeroport")
                                || nl.contains("aeropuerto")
                                || nl.contains("aeroporto")
                                || nl.contains("flughafen")
                                || nl.contains("luchthaven")
                                || nl.contains("аэропорт")
                                || nl.contains("공항")
                                || nl.contains("空港")
                                || nl.contains("机场")
                        };
                        let exact_name = if is_iata_query && amr.exact && is_airport {
                            2.8
                        } else if same_script && amr.exact && en == *amr_norm {
                            1.8
                        } else if is_standalone_bare_place
                            && amr.exact
                            && e.layer <= LAYER_LOCALITY
                            && e.popularity() >= 0.75
                        {
                            // Major non-Latin world capitals/countries queried by English exonym
                            // (e.g. "Tokyo" -> 東京都, "Beijing" -> 北京市, "Moscow" -> Москва).
                            1.8
                        } else if same_script && en == *amr_norm {
                            1.1
                        } else if same_script && en.starts_with(amr_norm.as_str()) {
                            0.8
                        } else {
                            0.0
                        };
                        let fine_pc_boost =
                            if e.layer == LAYER_POSTALCODE && is_fine_unit_postcode(amr_norm) {
                                2.2
                            } else {
                                0.0
                            };
                        let (layer_and_pop, anchor_b) = if is_standalone_bare_place {
                            let lp = match e.layer {
                                LAYER_COUNTRY..=LAYER_LOCALITY => 2.5 + e.popularity() * 3.8,
                                LAYER_POSTALCODE => 2.8 + fine_pc_boost + e.popularity() * 1.0,
                                LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD => {
                                    2.1 + e.popularity() * 2.0
                                }
                                LAYER_LANDMARK | LAYER_CAMPUS | LAYER_VENUE => {
                                    1.7 + e.popularity() * 2.4
                                }
                                LAYER_STREET => 1.0 + e.popularity() * 0.8,
                                _ => (layer_specificity_rank(e.layer) as f64) * 0.35 + e.popularity() * 1.1,
                            };
                            (lp, anchor_proximity_bonus(anchor_center, e.lat, e.lon, 1.4, 3.0))
                        } else {
                            let spec = (layer_specificity_rank(e.layer) as f64) * 0.35;
                            (
                                spec + fine_pc_boost + e.popularity() * 1.1,
                                anchor_proximity_bonus(anchor_center, e.lat, e.lon, 1.4, 3.0),
                            )
                        };
                        let rarity_b = if is_standalone_bare_place {
                            0.8
                        } else {
                            (amr_rarity / 8.0).min(1.6)
                        };
                        let s = layer_and_pop
                            + exact_name
                            + rarity_b
                            + (amr.len as f64).min(4.0) * 0.35
                            + anchor_b;
                        scored_ents.push((e, s));
                    }
                }
                scored_ents.sort_by(|a, b| {
                    b.1.total_cmp(&a.1)
                        .then_with(|| a.0.hilbert_id.cmp(&b.0.hilbert_id))
                });
                for (primary, ent_bonus) in scored_ents.into_iter().take(3) {
                    let (lat, lon) = if primary.layer == LAYER_STREET {
                        snap_street_to_anchor(&[primary], anchor_center, fine_unit_center)
                    } else {
                        (primary.lat, primary.lon)
                    };
                    let mut comps = resolve_txg_admin_for_entity(
                        macros,
                        locals,
                        lat,
                        lon,
                        primary.parent_admins,
                        NO_ADMIN,
                    );
                    enrich_components_from_matched(&mut comps, &all_matched_ents);
                    if primary.layer == LAYER_STREET {
                        comps.street = Some(primary.name.clone());
                    } else if primary.layer == LAYER_COUNTRY {
                        comps.country = Some(primary.name.clone());
                        comps.region = None;
                        comps.county = None;
                        comps.locality = None;
                        comps.postcode = None;
                        comps.neighbourhood = None;
                    } else if primary.layer == LAYER_REGION {
                        comps.region = Some(primary.name.clone());
                        comps.county = None;
                        comps.locality = None;
                        comps.postcode = None;
                        comps.neighbourhood = None;
                    } else if primary.layer == LAYER_COUNTY {
                        comps.county = Some(primary.name.clone());
                        comps.locality = None;
                        comps.postcode = None;
                        comps.neighbourhood = None;
                    } else if primary.layer == LAYER_LOCALITY {
                        comps.locality = Some(primary.name.clone());
                        comps.postcode = None;
                        comps.neighbourhood = None;
                    } else if primary.layer == LAYER_POSTALCODE {
                        // Always use the matched postcode itself so a nearby spatial postcode
                        // never duplicates into the label (e.g. "01310-200, São Paulo, 04858-144").
                        comps.postcode = Some(primary.name.clone());
                    }
                    let conflicting_toks =
                        collect_conflicting_tokens(&tokens, interp.mask, unit_mask);
                    let coverage =
                        (interp.mask.count_ones() as f64).min(meaningful_count) / meaningful_count;
                    let label = format_address_label(&primary.name, &comps);
                    let (bbox, geometry) = find_admin_bounds(macros, locals, primary);
                    let (score, confidence) = score_candidate(&ScoreInputs {
                        coverage,
                        idf_sum: if is_standalone_bare_place {
                            8.0
                        } else {
                            interp.idf_sum
                        },
                        compactness: if is_standalone_bare_place {
                            0.5
                        } else {
                            compactness
                        },
                        entity_prior: ent_bonus * 0.45,
                        precision_boost: 0.0,
                        admin_agree: 0.0,
                        anchor_bonus: 0.0,
                        postcode_adj: 0.0,
                        fine_unit_adj: 0.0,
                        dir_adj: 0.0,
                        avg_text_score,
                        min_text_score,
                        exact_amr_ratio,
                        focus_bias: focus_proximity_bias(focus_pt, lat, lon),
                        dropped_zip_penalty,
                        conflicting_count: conflicting_toks.len(),
                        match_level: layer_name(primary.layer),
                        specificity: layer_specificity_weight(primary.layer),
                        popularity: primary.popularity(),
                        num_amrs: interp.amr_indices.len(),
                        is_rescued: false,
                        is_overture: primary.source == SOURCE_OVERTURE,
                        has_unmapped_hn: !unmapped_hns.is_empty(),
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
                        bbox,
                        polygon: None,
                        geometry,
                        zoom: None,
                        properties: None,
                    });
                }
            }
        }

        // 2b. Standalone macro-admin fallback/elevation: for bare place queries (`"California"`,
        //     `"France"`, `"Canada"`, `"United States"`, `"London"`), ensure exact-name macro admins
        //     already loaded in `macros` are always considered with their exact polygon `bbox` even
        //     when a spilled ATTR posting list only materialized the first 48 Hilbert-ordered streets!
        if tokens.len() <= 4
            && extract_unmapped_house_numbers(&tokens, unit_mask).is_empty()
            && !attr_has_street_suffix(&normalize_attribute(trimmed))
        {
            let q_norm = normalize_attribute(trimmed);
            let is_iata = tokens.len() == 1
                && tokens[0].len() == 3
                && tokens[0].bytes().all(|b| b.is_ascii_alphabetic());
            if !is_iata && q_norm.len() >= 3 {
                for admin in macros {
                    let admin_norm = normalize_attribute(&admin.name);
                    let exact_admin = admin_norm == q_norm;
                    let fuzzy_admin = !exact_admin
                        && admin.popularity() >= 0.72
                        && is_fuzzy_eligible(&q_norm)
                        && damerau_levenshtein_bounded(&q_norm, &admin_norm, 1) == Some(1);
                    if !exact_admin && !fuzzy_admin {
                        continue;
                    }
                    let mut comps = resolve_txg_admin_for_point(macros, locals, admin.lat, admin.lon);
                    match admin.layer {
                        LAYER_COUNTRY => {
                            comps.country = Some(admin.name.clone());
                            comps.region = None;
                            comps.county = None;
                            comps.locality = None;
                            comps.postcode = None;
                            comps.neighbourhood = None;
                        }
                        LAYER_REGION => {
                            comps.region = Some(admin.name.clone());
                            comps.county = None;
                            comps.locality = None;
                            comps.postcode = None;
                            comps.neighbourhood = None;
                        }
                        LAYER_COUNTY => {
                            comps.county = Some(admin.name.clone());
                            comps.locality = None;
                            comps.postcode = None;
                            comps.neighbourhood = None;
                        }
                        LAYER_LOCALITY => {
                            comps.locality = Some(admin.name.clone());
                            comps.postcode = None;
                            comps.neighbourhood = None;
                        }
                        _ => {}
                    }
                    let label = format_address_label(&admin.name, &comps);
                    let bbox = admin.geometry.as_ref().and_then(admin_geom_bbox);
                    let geometry = admin
                        .geometry
                        .as_ref()
                        .and_then(|g| geometry_to_compact_geojson(g, 16));
                    let ent_bonus = 2.5
                        + admin.popularity() * 3.8
                        + if exact_admin {
                            1.8
                        } else if admin.popularity() >= 0.75 {
                            3.0
                        } else {
                            1.4
                        }
                        + 0.8
                        + (tokens.len() as f64).min(4.0) * 0.35;
                    let (score, confidence) = score_candidate(&ScoreInputs {
                        coverage: 1.0,
                        idf_sum: 8.0,
                        compactness: 0.5,
                        entity_prior: ent_bonus * 0.45,
                        precision_boost: 0.0,
                        admin_agree: 0.0,
                        anchor_bonus: 0.0,
                        postcode_adj: 0.0,
                        fine_unit_adj: 0.0,
                        dir_adj: 0.0,
                        avg_text_score: if exact_admin {
                            1.0
                        } else if admin.popularity() >= 0.75 {
                            0.96
                        } else {
                            0.92
                        },
                        min_text_score: if exact_admin {
                            1.0
                        } else if admin.popularity() >= 0.75 {
                            0.96
                        } else {
                            0.92
                        },
                        exact_amr_ratio: if exact_admin {
                            1.0
                        } else if admin.popularity() >= 0.75 {
                            0.95
                        } else {
                            0.75
                        },
                        focus_bias: focus_proximity_bias(focus_pt, admin.lat, admin.lon),
                        dropped_zip_penalty: 0.0,
                        conflicting_count: 0,
                        match_level: layer_name(admin.layer),
                        specificity: layer_specificity_weight(admin.layer),
                        popularity: admin.popularity(),
                        num_amrs: 1,
                        is_rescued: false,
                        is_overture: false,
                        has_unmapped_hn: false,
                    });
                    candidates.push(TxgHit {
                        label,
                        name: admin.name.clone(),
                        lat: admin.lat,
                        lon: admin.lon,
                        layer: layer_name(admin.layer).to_string(),
                        match_level: layer_name(admin.layer).to_string(),
                        confidence,
                        score,
                        shard_id: root.shard_id.clone(),
                        housenumber: None,
                        unit: None,
                        apn: None,
                        postcode: None,
                        highlights: Vec::new(),
                        matched_tokens: vec![q_norm.clone()],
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
            let mut comps = resolve_txg_admin_for_entity(
                macros,
                locals,
                hit.lat,
                hit.lon,
                st.parent_admins,
                hit.locality_override,
            );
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
            let (score, confidence) = score_candidate(&ScoreInputs {
                coverage: 1.0,
                idf_sum: 0.0,
                compactness: 0.0,
                entity_prior: sim * 3.0,
                precision_boost: hit.precision_boost,
                admin_agree: 0.0,
                anchor_bonus: anchor_b,
                postcode_adj: pc_adj,
                fine_unit_adj: 0.0,
                dir_adj: 0.0,
                avg_text_score: *sim,
                min_text_score: *sim,
                exact_amr_ratio: 0.0,
                focus_bias: focus_proximity_bias(focus_pt, hit.lat, hit.lon),
                dropped_zip_penalty: 0.0,
                conflicting_count: 0,
                match_level: hit.match_level,
                specificity: if hit.match_level == "parcel" { 1.02 } else { 1.00 },
                popularity: st.popularity(),
                num_amrs: 1,
                is_rescued: true,
                is_overture: false,
                has_unmapped_hn: false,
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
                housenumber: Some(hn.clone()),
                unit: unit_display.clone(),
                apn: hit.apn,
                postcode: comps.postcode.clone(),
                highlights: Vec::new(),
                matched_tokens: vec![normalize_attribute(&st.name)],
                conflicting_tokens: Vec::new(),
                components: Some(comps),
                bbox: None,
                polygon: None,
                geometry: None,
                zoom: None,
                properties: None,
            });
        }
    }

    candidates.extend(overlay_hits);
    let results = dedup_ranked_hits(candidates, limit);

    Ok(Step::Done(TxgSearchResponse {
        query: query.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

fn has_intersection_connector(raw: &str, tokens: &[String]) -> bool {
    if raw.contains('&') || raw.contains('@') || raw.contains(" / ") {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("corner of ") || lower.contains("intersection of ") {
        return true;
    }
    tokens
        .iter()
        .skip(1)
        .take(tokens.len().saturating_sub(2))
        .any(|t| matches!(t.as_str(), "and" | "at" | "et" | "und" | "y"))
}

fn collect_txg_street_intersections<'a>(
    si: usize,
    group_a: &[&'a TxgEntity],
    group_b: &[&'a TxgEntity],
    addr_by_street: &std::collections::HashMap<(usize, u32), Vec<TxgAddr>>,
    out: &mut Vec<(&'a TxgEntity, &'a TxgEntity, f64, f64, f64)>,
) {
    for &ea in group_a {
        let na = normalize_attribute(&ea.name);
        let addrs_a = addr_by_street.get(&(si, ea.hilbert_id));
        for &eb in group_b {
            if ea.hilbert_id == eb.hilbert_id || na == normalize_attribute(&eb.name) {
                continue;
            }
            // Quick 15 km bounding guard between street centroids before detailed checks.
            if haversine_meters(ea.lat, ea.lon, eb.lat, eb.lon) > 15_000.0 {
                continue;
            }
            let mut best: Option<(f64, f64, f64)> = None;
            // 1. Exact polyline-vs-polyline crossing or T-junction projection.
            if ea.polyline.len() >= 2 && eb.polyline.len() >= 2 {
                best = closest_polyline_pair(&ea.polyline, &eb.polyline);
            }
            // 2. Rooftop address-cloud corner matching (handles long MultiLineString streets
            //    whose simplified polyline only retained one sub-segment!).
            if best.is_none_or(|b| b.2 > 20.0) {
                let addrs_b = addr_by_street.get(&(si, eb.hilbert_id));
                if let (Some(aa), Some(ab)) = (addrs_a, addrs_b) {
                    let step_a = (aa.len() / 240).max(1);
                    let step_b = (ab.len() / 240).max(1);
                    for a in aa.iter().step_by(step_a) {
                        for b in ab.iter().step_by(step_b) {
                            if (a.lat - b.lat).abs() > 0.0012 || (a.lon - b.lon).abs() > 0.0016 {
                                continue;
                            }
                            let d = haversine_meters(a.lat, a.lon, b.lat, b.lon);
                            if best.is_none_or(|cur| d < cur.2) {
                                best = Some(((a.lat + b.lat) * 0.5, (a.lon + b.lon) * 0.5, d));
                            }
                        }
                    }
                }
                // Cross-check rooftops against opposite polyline too!
                if best.is_none_or(|b| b.2 > 20.0) {
                    if let Some(aa) = addrs_a {
                        if eb.polyline.len() >= 2 {
                            let step_a = (aa.len() / 200).max(1);
                            for a in aa.iter().step_by(step_a) {
                                for sb in eb.polyline.windows(2) {
                                    let (pla, plo, d) = project_point_to_seg((a.lat, a.lon), sb[0], sb[1]);
                                    if best.is_none_or(|cur| d < cur.2) {
                                        best = Some(((a.lat + pla) * 0.5, (a.lon + plo) * 0.5, d));
                                    }
                                }
                            }
                        }
                    }
                    if let Some(ab) = addrs_b {
                        if ea.polyline.len() >= 2 {
                            let step_b = (ab.len() / 200).max(1);
                            for b in ab.iter().step_by(step_b) {
                                for sa in ea.polyline.windows(2) {
                                    let (pla, plo, d) = project_point_to_seg((b.lat, b.lon), sa[0], sa[1]);
                                    if best.is_none_or(|cur| d < cur.2) {
                                        best = Some(((b.lat + pla) * 0.5, (b.lon + plo) * 0.5, d));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Some((la, lo, d)) = best {
                if d <= 110.0 {
                    out.push((ea, eb, la, lo, d));
                }
            }
        }
    }
}

fn closest_polyline_pair(a: &[(f64, f64)], b: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    let mut best_d = f64::INFINITY;
    let mut best_pt: Option<(f64, f64)> = None;
    for sa in a.windows(2) {
        let (a1, a2) = (sa[0], sa[1]);
        for sb in b.windows(2) {
            let (b1, b2) = (sb[0], sb[1]);
            if let Some((ix_lat, ix_lon)) = seg_intersect_2d(a1, a2, b1, b2) {
                return Some((ix_lat, ix_lon, 0.0));
            }
            // Exact point-to-segment projection handles T-junctions (e.g. 4th St terminating at
            // Market St) and simplified multi-block polylines where endpoints are >100m apart.
            for (pt, seg_start, seg_end) in [
                (a1, b1, b2),
                (a2, b1, b2),
                (b1, a1, a2),
                (b2, a1, a2),
            ] {
                let (proj_la, proj_lo, d) = project_point_to_seg(pt, seg_start, seg_end);
                if d < best_d {
                    best_d = d;
                    best_pt = Some(((pt.0 + proj_la) * 0.5, (pt.1 + proj_lo) * 0.5));
                }
            }
        }
    }
    best_pt.map(|(la, lo)| (la, lo, best_d))
}

fn project_point_to_seg(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> (f64, f64, f64) {
    let cos_lat = p.0.to_radians().cos().abs().max(0.2);
    let dx = (b.1 - a.1) * cos_lat;
    let dy = b.0 - a.0;
    let denom = dx * dx + dy * dy;
    let t = if denom > 1e-18 {
        (((p.1 - a.1) * cos_lat * dx + (p.0 - a.0) * dy) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cla = a.0 + t * (b.0 - a.0);
    let clo = a.1 + t * (b.1 - a.1);
    (cla, clo, haversine_meters(p.0, p.1, cla, clo))
}

fn seg_intersect_2d(
    p1: (f64, f64),
    p2: (f64, f64),
    p3: (f64, f64),
    p4: (f64, f64),
) -> Option<(f64, f64)> {
    let d1x = p2.1 - p1.1;
    let d1y = p2.0 - p1.0;
    let d2x = p4.1 - p3.1;
    let d2y = p4.0 - p3.0;
    let denom = d1x * d2y - d1y * d2x;
    if denom.abs() < 1e-15 {
        return None;
    }
    let rx = p3.1 - p1.1;
    let ry = p3.0 - p1.0;
    let t = (rx * d2y - ry * d2x) / denom;
    let u = (rx * d1y - ry * d1x) / denom;
    if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
        Some((p1.0 + t * d1y, p1.1 + t * d1x))
    } else {
        None
    }
}

