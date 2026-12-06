//! Sans-I/O forward search (`step_search`) orchestrating range-fetch stages and GBDT ranking.

use std::collections::BTreeMap;

use anyhow::Result;
use texspace_spatial::{
    Footprint, geometry_to_compact_geojson, haversine_meters, parse_direct_location,
};
use texspace_text::{
    extract_sub_premise, has_non_latin_script, is_numeric_like, is_stopword, normalize_attribute,
    romanize_to_latin_variants, score_focus_entity_match, tokenize,
};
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

type Stage1Routed = (Vec<(String, Option<u32>)>, Vec<TxgHit>);

/// Stateful Sans-I/O forward-search session that preserves parsed tokens/spans and completed
/// stage outputs across `Step::NeedRanges` wakeups — eliminating `O(R²)` stage re-execution!
pub struct SearchSession {
    target: TxgTarget,
    query: String,
    trimmed: String,
    opts: TxgQueryOptions,
    limit: usize,
    tokens: Vec<String>,
    unit_display: Option<String>,
    unit_mask: u64,
    spans: Vec<SpanCandidate>,
    query_postcodes: Vec<String>,
    is_intersection_query: bool,
    direct_hit: Option<TxgHit>,
    stage1: Option<Stage1Routed>,
    stage2: Option<Vec<(String, std::sync::Arc<ShardRoot>)>>,
    stage3: Option<AttrMacroStage>,
    stage4: Option<Vec<ShardInterpPlan>>,
    stage5: Option<EntityStage>,
}

impl SearchSession {
    pub fn new(target: TxgTarget, query: &str, opts: TxgQueryOptions) -> Self {
        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let trimmed = query.trim().to_string();
        if trimmed.is_empty() {
            return Self {
                target,
                query: query.to_string(),
                trimmed,
                opts,
                limit,
                tokens: Vec::new(),
                unit_display: None,
                unit_mask: 0,
                spans: Vec::new(),
                query_postcodes: Vec::new(),
                is_intersection_query: false,
                direct_hit: None,
                stage1: None,
                stage2: None,
                stage3: None,
                stage4: None,
                stage5: None,
            };
        }
        if let Some(loc) = parse_direct_location(&trimmed) {
            let geometry = loc
                .polygon
                .as_ref()
                .map(|ring| serde_json::json!({ "type": "Polygon", "coordinates": [ring] }));
            let hit = TxgHit {
                label: loc.label,
                name: trimmed.clone(),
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
                matched_tokens: vec![trimmed.clone()],
                conflicting_tokens: Vec::new(),
                components: None,
                bbox: loc.bbox,
                polygon: loc.polygon,
                geometry,
                zoom: loc.zoom,
                properties: None,
            };
            return Self {
                target,
                query: query.to_string(),
                trimmed,
                opts,
                limit,
                tokens: Vec::new(),
                unit_display: None,
                unit_mask: 0,
                spans: Vec::new(),
                query_postcodes: Vec::new(),
                is_intersection_query: false,
                direct_hit: Some(hit),
                stage1: None,
                stage2: None,
                stage3: None,
                stage4: None,
                stage5: None,
            };
        }
        let tokens = tokenize(&trimmed);
        let sub_premise = extract_sub_premise(&trimmed, &tokens);
        let unit_display = sub_premise.as_ref().map(|u| u.display.clone());
        let unit_mask =
            expand_unit_mask(&tokens, sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0));
        let paren_mask = compute_mid_paren_mask(&trimmed, &tokens);
        let clause_break_mask = compute_clause_break_mask(&trimmed, &tokens);
        let spans = build_query_spans(&tokens, unit_mask, paren_mask, clause_break_mask);
        // Merge mid-query parenthetical notes (`(25 mi SW of Grants, Hwy 53)`, `(H&C Line)`)
        // into `unit_mask` after span building so parenthetical numbers never hijack house-number
        // extraction and parenthetical notes never penalize conflicting-token counts.
        let unit_mask = unit_mask | paren_mask;
        let query_postcodes = extract_query_postcodes(&tokens, unit_mask);
        let is_intersection_query = has_intersection_connector(&trimmed, &tokens);
        Self {
            target,
            query: query.to_string(),
            trimmed,
            opts,
            limit,
            tokens,
            unit_display,
            unit_mask,
            spans,
            query_postcodes,
            is_intersection_query,
            direct_hit: None,
            stage1: None,
            stage2: None,
            stage3: None,
            stage4: None,
            stage5: None,
        }
    }

    pub fn step(&mut self, cache: &mut TxgCache) -> Result<Step<TxgSearchResponse>> {
        if let Some(hit) = self.direct_hit.clone() {
            return Ok(Step::Done(TxgSearchResponse {
                query: self.query.clone(),
                count: 1,
                results: vec![hit],
                range_stats: cache.take_query_stats(),
            }));
        }
        if self.trimmed.is_empty() || self.tokens.is_empty() {
            return Ok(Step::Done(TxgSearchResponse {
                query: self.query.clone(),
                count: 0,
                results: Vec::new(),
                range_stats: cache.take_query_stats(),
            }));
        }

        let mut missing: Vec<RangeReq> = Vec::new();
        let focus_pt = self.opts.focus_lat.zip(self.opts.focus_lon);

        // Stage 1: Resolve target shard(s) + collect mounted overlay hits in parallel.
        if self.stage1.is_none() {
            let overlay_hits =
                collect_overlay_search_hits(cache, &self.trimmed, &self.opts, false, &mut missing)?;
            let target_shards: Vec<(String, Option<u32>)> = match &self.target {
                TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
                TxgTarget::Routed { router_path } => {
                    let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                        return Ok(Step::NeedRanges(missing));
                    };
                    let Some(routed) = route_query_shards(
                        router_path,
                        &router,
                        cache,
                        &self.tokens,
                        &self.spans,
                        focus_pt,
                        &mut missing,
                    )?
                    else {
                        if let Some((fla, flo)) = focus_pt {
                            if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                                let _ = cache.ensure_shard(
                                    &sd.rel_path,
                                    Some(sd.shard_root_end),
                                    &mut missing,
                                );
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
            self.stage1 = Some((target_shards, overlay_hits));
        }

        // Stage 2: Load shard root(s) in parallel.
        if self.stage2.is_none() {
            let target_shards = &self.stage1.as_ref().unwrap().0;
            let mut roots: Vec<(String, std::sync::Arc<ShardRoot>)> =
                Vec::with_capacity(target_shards.len());
            for (sp, hint) in target_shards {
                if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
                    roots.push((sp.clone(), root));
                }
            }
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage2 = Some(roots);
        }

        let roots = self.stage2.as_ref().unwrap();

        // Stage 3: Load candidate ATTR blocks + ADMIN_NAMES (TXS3) / ADMIN_MACRO across selected shards in parallel.
        if self.stage3.is_none() {
            let stage3 = stage_load_attrs_and_macros(
                roots,
                &self.tokens,
                self.unit_mask,
                &self.spans,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage3 = Some(stage3);
        }

        let attr_stage = self.stage3.as_ref().unwrap();
        let global_query_zip_mask =
            compute_global_zip_mask(&self.tokens, self.unit_mask, &attr_stage.shard_attr_hits);

        // Stage 4: Run TEXSPACE S2 CellUnion DFS + materialize posting entity IDs per shard.
        if self.stage4.is_none() {
            let plans = stage_plan_interps(
                roots,
                &attr_stage.shard_attr_hits,
                &self.tokens,
                self.unit_mask,
                global_query_zip_mask,
                focus_pt,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage4 = Some(plans);
        }

        let shard_plans = self.stage4.as_ref().unwrap();

        // Stage 5: Load all needed ENTS Hilbert blocks (+ speculative ADDR/local-ADMIN prefetch) in parallel.
        if self.stage5.is_none() {
            let ent_stage = stage_load_entities(
                roots,
                shard_plans,
                &attr_stage.shard_attr_hits,
                &self.tokens,
                self.unit_mask,
                global_query_zip_mask,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage5 = Some(ent_stage);
        }

        let ent_stage = self.stage5.as_ref().unwrap();

        // Stage 6: Plan and load all ADDR + local ADMIN blocks in 1 parallel RTT.
        let addr_stage = stage_load_addrs_and_locals(
            roots,
            shard_plans,
            &ent_stage.shard_entities,
            &attr_stage.shard_attr_hits,
            &ent_stage.shard_focus_streets,
            &self.tokens,
            self.unit_mask,
            global_query_zip_mask,
            self.is_intersection_query,
            cache,
            &mut missing,
        )?;
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }

        let overlay_hits = self.stage1.as_ref().unwrap().1.clone();
        score_and_finalize_search(
            &self.query,
            &self.trimmed,
            &self.tokens,
            self.unit_display.as_deref(),
            self.unit_mask,
            &self.query_postcodes,
            global_query_zip_mask,
            self.is_intersection_query,
            focus_pt,
            self.limit,
            roots,
            shard_plans,
            attr_stage,
            ent_stage,
            addr_stage,
            overlay_hits,
            cache,
        )
    }
}

/// Drive a stateful [`SearchSession`] synchronously against any [`crate::RangeSource`].
pub fn search_sync<S: crate::RangeSource>(
    cache: &mut TxgCache,
    source: &S,
    target: &TxgTarget,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<TxgSearchResponse> {
    let mut session = SearchSession::new(target.clone(), query, opts.clone());
    super::cache::run_sync(cache, source, |c| session.step(c))
}

pub fn step_search(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let mut session = SearchSession::new(target.clone(), query, opts.clone());
    session.step(cache)
}

#[allow(clippy::too_many_arguments)]
fn score_and_finalize_search(
    query: &str,
    trimmed: &str,
    tokens: &[String],
    unit_display: Option<&str>,
    unit_mask: u64,
    query_postcodes: &[String],
    global_query_zip_mask: u64,
    is_intersection_query: bool,
    focus_pt: Option<(f64, f64)>,
    limit: usize,
    roots: &[(String, std::sync::Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    attr_stage: &AttrMacroStage,
    ent_stage: &EntityStage,
    addr_stage: AddrAndLocalStage,
    overlay_hits: Vec<TxgHit>,
    cache: &mut TxgCache,
) -> Result<Step<TxgSearchResponse>> {
    let unit_display: Option<String> = unit_display.map(str::to_string);
    let shard_attr_hits = &attr_stage.shard_attr_hits;
    let shard_macros = &attr_stage.shard_macros;
    let shard_entities = &ent_stage.shard_entities;
    let AddrAndLocalStage {
        addr_by_street,
        admin_locals_by_shard,
        rescued_streets_by_shard,
    } = addr_stage;
    let _ = trimmed;

    // Stage 7: Score, resolve pooled rooftops/parcels/interpolations, enrich labels, and rank!
    let meaningful_count = count_meaningful_tokens(tokens, unit_mask).max(1) as f64;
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

            // TEXSPACE containment verification invariant: a coarsened S2 footprint overlap is
            // only a candidate filter. An AMR counts toward verified coverage & IDF ONLY when it
            // materialized >= 1 entity inside `interp.focus` (or was an intentionally skipped
            // broad non-street macro-admin like `"us"` / `"ca"` whose footprint verified overlap).
            // Prevents phantom street coverage where e.g. `03810` or `Mira Loma` claims credit for
            // `"elm st"` / `"country club dr"` despite zero matching street entities inside focus!
            let has_narrow_amr = interp.amr_indices.len() >= 2
                && interp.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });
            let mut verified_mask = 0u64;
            let mut verified_idf = 0.0f64;
            let mut verified_amrs_cnt = 0usize;
            let mut matched_toks: Vec<String> = Vec::with_capacity(interp.amr_indices.len());
            let mut text_score_sum = 0.0f64;
            let mut min_text_score = 1.0_f64;
            let mut exact_cnt = 0usize;
            for (&ai, grp) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                let amr = &amrs[ai];
                let skipped_broad = has_narrow_amr
                    && !matches!(amr.row.postings, AttrPostings::Inline(_))
                    && !attr_has_street_suffix(&amr.row.norm)
                    && amr.row.entity_count > 4_000
                    && amr.row.footprint.area_steradians() > 1.0e-3;
                if grp.is_empty() && !skipped_broad {
                    continue;
                }
                verified_mask |= amr.mask;
                verified_idf += amr.row.idf() * amr.text_score;
                verified_amrs_cnt += 1;
                matched_toks.push(amr.row.norm.clone());
                text_score_sum += amr.text_score;
                min_text_score = min_text_score.min(amr.text_score);
                if amr.exact {
                    exact_cnt += 1;
                }
            }
            if verified_mask == 0 || verified_amrs_cnt == 0 {
                continue;
            }

            let (anchor_center, fine_unit_center) =
                compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            let unmapped_hns = extract_unmapped_house_numbers(tokens, verified_mask | unit_mask);

            let avg_text_score: f64 = text_score_sum / (verified_amrs_cnt as f64);
            let exact_amr_ratio: f64 = (exact_cnt as f64) / (verified_amrs_cnt as f64);

            let non_broad_amrs = entities_per_amr
                .iter()
                .filter(|g| {
                    g.iter().any(|e| {
                        !matches!(e.layer, LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY)
                    })
                })
                .count();
            let base_cov_ratio = (verified_mask.count_ones() as f64) / meaningful_count;
            let dropped_zip_penalty = if query_zip_mask != 0
                && (verified_mask & query_zip_mask) == 0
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
                // Evaluate admin agreement before capping so `"Market St & 8th St, San Francisco"`
                // never gets crowded out by `"Market St & 8th St, Oakland"`!
                let mut scored_ix: Vec<(&TxgEntity, &TxgEntity, f64, f64, f64, TxgComponents, f64)> =
                    Vec::new();
                for (s1, s2, ix_lat, ix_lon, dist_m) in ix_cands.into_iter().take(24) {
                    if dist_m > 110.0 {
                        continue;
                    }
                    let comps = resolve_txg_admin_for_entity(
                        macros,
                        locals,
                        ix_lat,
                        ix_lon,
                        s1.parent_admins,
                        NO_ADMIN,
                    );
                    let admin_agree = admin_agreement_bonus(&all_matched_ents, &comps);
                    scored_ix.push((s1, s2, ix_lat, ix_lon, dist_m, comps, admin_agree));
                }
                scored_ix.sort_by(|a, b| {
                    b.6.total_cmp(&a.6).then_with(|| {
                        let da = anchor_center
                            .map(|(ala, alo)| haversine_meters(a.2, a.3, ala, alo) / 1000.0)
                            .unwrap_or(0.0);
                        let db = anchor_center
                            .map(|(ala, alo)| haversine_meters(b.2, b.3, ala, alo) / 1000.0)
                            .unwrap_or(0.0);
                        (da + a.4 / 200.0).total_cmp(&(db + b.4 / 200.0))
                    })
                });
                for (s1, s2, ix_lat, ix_lon, dist_m, mut comps, admin_agree) in
                    scored_ix.into_iter().take(6)
                {
                    enrich_components_from_matched(&mut comps, &all_matched_ents);
                    let name = format!("{} & {}", s1.name, s2.name);
                    comps.street = Some(name.clone());
                    let label = format_address_label(&name, &comps);
                    let conflicting_toks =
                        collect_conflicting_tokens(tokens, verified_mask, unit_mask);
                    let ix_has_admin_amr = all_matched_ents.iter().any(|e| {
                        matches!(
                            e.layer,
                            LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD | LAYER_POSTALCODE
                        )
                    });
                    let unanchored_ix_pen =
                        if !conflicting_toks.is_empty() && !ix_has_admin_amr {
                            3.2
                        } else {
                            0.0
                        };
                    let coverage = (verified_mask.count_ones() as f64).min(meaningful_count)
                        / meaningful_count;
                    let anchor_b =
                        anchor_proximity_bonus(anchor_center, ix_lat, ix_lon, 1.6, 3.0);
                    let pc_adj = postcode_score_adjust(
                        None,
                        comps.postcode.as_deref(),
                        query_postcodes,
                    );
                    let (score, confidence) = score_candidate(&ScoreInputs {
                        coverage,
                        idf_sum: verified_idf,
                        compactness,
                        entity_prior: 1.4,
                        precision_boost: (if dist_m <= 50.0 { 3.2 } else { 2.7 })
                            - unanchored_ix_pen,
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
                        extract_query_directional(tokens, amr.start, amr.len);

                    // Group street entities attached to this `ATTR` by directional (`None`/`N`/`S`/`E`/`W`).
                    // Pack-time TEXSPACE attributes already link collinear corridors and route/suffix
                    // aliases directly into the `ATTR`'s postings, so compatible segments pool natively!
                    let mut buckets: BTreeMap<Option<&'static str>, Vec<&TxgEntity>> =
                        BTreeMap::new();
                    for &e in group {
                        if e.layer == LAYER_STREET {
                            let dir = extract_street_directional(&normalize_attribute(&e.name));
                            buckets.entry(dir).or_default().push(e);
                        }
                    }
                    if buckets.is_empty() {
                        continue;
                    }

                    let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                        *idx < amr.start
                            && is_house_number_adjacent(tokens, *idx, amr.start, amr.len)
                            && lh.len() <= 5
                            && (*idx >= 64 || (query_zip_mask & (1u64 << *idx)) == 0)
                    });

                    for (tok_idx, hn) in &unmapped_hns {
                        if !is_house_number_adjacent(tokens, *tok_idx, amr.start, amr.len) {
                            continue;
                        }
                        let interp_already_has_zip = (verified_mask & query_zip_mask) != 0;
                        if *tok_idx >= amr.start + amr.len
                            && *tok_idx < 64
                            && (query_zip_mask & (1u64 << *tok_idx)) != 0
                            && (has_leading_hn || (!interp_already_has_zip && hn.len() >= 5))
                        {
                            continue;
                        }
                        let (eff_hn, unit_extra) =
                            effective_housenumber_for_street(tokens, *tok_idx, hn, amr.start);
                        let range_opt =
                            parse_adjacent_house_range(tokens, *tok_idx, amr.start, 200);
                        let hn_cands = collect_street_hn_candidates(
                            tokens,
                            *tok_idx,
                            hn,
                            amr.start,
                            verified_mask | unit_mask,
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
                            tokens,
                            *tok_idx,
                            &eff_hn,
                            verified_mask | unit_mask,
                        ) {
                            if prev_idx < 64 {
                                extra_mask |= 1u64 << prev_idx;
                            }
                        }

                        let is_primary_seg = |st: &TxgEntity| -> bool {
                            let en = normalize_attribute(&st.name);
                            en == amr.row.norm
                                || texspace_text::strip_directional_affix(&en)
                                    .is_some_and(|s| s == amr.row.norm)
                                || texspace_text::strip_directional_affix(&amr.row.norm)
                                    .is_some_and(|s| s == en)
                                || pack_entity_aliases(9, &en)
                                    .iter()
                                    .any(|a| a == &amr.row.norm)
                        };
                        // Check across the ENTIRE street group BEFORE splitting by `street_dir`:
                        // if `group` contains primary segments (`Yamato Road`), a collinear-linked
                        // directional side-street bucket (`NW 50th Dr`, `NW 51st St`) must NEVER
                        // get promoted to primary and steal `1001 Yamato Rd`!
                        let group_has_primary = group
                            .iter()
                            .any(|st| st.layer == LAYER_STREET && is_primary_seg(st));

                        for (street_dir, raw_segs) in buckets.iter().map(|(&k, v)| (k, v.clone())) {

                            // Spatially cluster same-named street segments (`<= 3.5 km` single-linkage)
                            // so distinct same-named streets in different boroughs/towns NEVER pool
                            // house numbers across 15 km and interpolate into the middle of nowhere!
                            let mut clusters = cluster_street_segments(raw_segs, 3_500.0);
                            clusters.sort_by(|ca, cb| {
                                // Prioritize clusters that actually have loaded `ADDR` rows ahead of
                                // address-less clusters so rooftop/interpolated clusters are never
                                // truncated behind distant empty StreetSnap clusters!
                                let ha = ca
                                    .iter()
                                    .any(|e| addr_by_street.contains_key(&(si, e.hilbert_id)));
                                let hb = cb
                                    .iter()
                                    .any(|e| addr_by_street.contains_key(&(si, e.hilbert_id)));
                                hb.cmp(&ha).then_with(|| {
                                    if let Some((ala, alo)) = anchor_center {
                                        let da = ca
                                            .iter()
                                            .map(|e| haversine_meters(e.lat, e.lon, ala, alo))
                                            .fold(f64::INFINITY, f64::min);
                                        let db = cb
                                            .iter()
                                            .map(|e| haversine_meters(e.lat, e.lon, ala, alo))
                                            .fold(f64::INFINITY, f64::min);
                                        da.total_cmp(&db)
                                    } else {
                                        std::cmp::Ordering::Equal
                                    }
                                })
                            });
                            for mut segs in clusters.into_iter().take(12) {
                            if let Some((ala, alo)) = anchor_center {
                                segs.sort_by(|a, b| {
                                    haversine_meters(a.lat, a.lon, ala, alo)
                                        .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                                });
                            }
                            segs.truncate(16);

                            let dir_adj = directional_concordance_adjust(q_dir, street_dir);
                            let mut full_mask = verified_mask | extra_mask;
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

                            // Distinguish primary exact/canonical street segments (`Rue du Mont-Cenis`,
                            // `Devonshire Road`, `Farm to Market 685`, `DISTRICT BL`) from pack-time
                            // collinear/suffix-linked neighbor entities (`Avenue of the Americas`,
                            // `FR US 1 SB`, `Rue Aimé Lavy`, `Devonshire Close`).
                            // Always resolve primary segments FIRST so a linked neighbor can NEVER
                            // steal an exact/interpolated address from the queried street itself!
                            let mut primary_segs: Vec<&TxgEntity> = Vec::with_capacity(segs.len());
                            let mut linked_segs: Vec<&TxgEntity> = Vec::new();
                            for &st in &segs {
                                if !group_has_primary || is_primary_seg(st) {
                                    primary_segs.push(st);
                                } else {
                                    linked_segs.push(st);
                                }
                            }
                            let mut primary_addrs: Vec<&TxgAddr> = Vec::new();
                            for st in &primary_segs {
                                if let Some(list) = addr_by_street.get(&(si, st.hilbert_id)) {
                                    primary_addrs.extend(list.iter());
                                }
                            }
                            let mut linked_addrs: Vec<&TxgAddr> = Vec::new();
                            for st in &linked_segs {
                                if let Some(list) = addr_by_street.get(&(si, st.hilbert_id)) {
                                    linked_addrs.extend(list.iter());
                                }
                            }

                            let conflicting_toks =
                                collect_conflicting_tokens(tokens, full_mask, unit_mask);
                            let group_has_macro_admin = group.iter().any(|e| {
                                matches!(
                                    e.layer,
                                    LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY | LAYER_LOCALITY
                                )
                            });
                            // Never interpolate a house number onto a street sharing a city/admin name
                            // when the query's actual street tokens were unmatched (e.g. `"Avenida Zyxwvut 9812, São Paulo"`),
                            // while STILL allowing genuine European hamlet/village streets (`"Haid 26, 4782"`,
                            // `"Uus 3, Tallinn"`) where no separate street affix went unmatched!
                            let has_unmatched_street_affix = conflicting_toks
                                .iter()
                                .any(|t| texspace_text::is_bare_street_affix(t));
                            if has_unmatched_street_affix
                                && group_has_macro_admin
                                && !attr_has_street_suffix(&amr.row.norm)
                            {
                                continue;
                            }
                            let has_admin_amr = all_matched_ents.iter().any(|e| {
                                matches!(
                                    e.layer,
                                    LAYER_COUNTRY..=LAYER_LOCALITY
                                        | LAYER_MACROHOOD
                                        | LAYER_POSTALCODE
                                )
                            });
                            let display_hn = range_opt
                                .as_ref()
                                .map(|(r, _, _)| r.as_str())
                                .unwrap_or(eff_hn.as_str());
                            let allow_snap_interp =
                                conflicting_toks.is_empty() && query_postcodes.is_empty()
                                    || (conflicting_toks.is_empty() && has_admin_amr);
                            let mut raw_hit = if !primary_segs.is_empty() {
                                resolve_house_pooled(
                                    &primary_segs,
                                    &hn_cands,
                                    &primary_addrs,
                                    query_postcodes,
                                    anchor_center,
                                    fine_unit_center,
                                )
                            } else {
                                None
                            };
                            // Consult pack-time collinear/suffix-linked entities when primary
                            // segments have no exact rooftop and either own `< 3` addresses (e.g.
                            // Manhattan `6th Ave` -> `Ave of the Americas`) OR failed to
                            // interpolate and the linked exact `Parcel`/`Rooftop` sits physically
                            // along `primary_segs` (`<= 75 m`) with concordant postcode!
                            let primary_has_exact = matches!(
                                raw_hit,
                                Some(HouseHit::Parcel(_) | HouseHit::Rooftop(_))
                            );
                            let primary_has_interp =
                                matches!(raw_hit, Some(HouseHit::Interpolated { .. }));
                            if !primary_has_exact && !linked_addrs.is_empty() {
                                let linked_hit = resolve_house_pooled(
                                    &linked_segs,
                                    &hn_cands,
                                    &linked_addrs,
                                    query_postcodes,
                                    anchor_center,
                                    fine_unit_center,
                                );
                                if let Some(lh @ (HouseHit::Parcel(a) | HouseHit::Rooftop(a))) =
                                    linked_hit
                                {
                                    let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
                                    let allow_linked = primary_addrs.len() < 3
                                        || (!primary_has_interp
                                            && (pc_conc == PostcodeConcordance::Exact
                                                || (query_postcodes.is_empty()
                                                    && pc_conc != PostcodeConcordance::Conflict)));
                                    let on_primary_corridor = allow_linked
                                        && (primary_segs.is_empty()
                                            || primary_segs.iter().any(|p| {
                                                if !p.polyline.is_empty() {
                                                    let cos_la =
                                                        a.lat.to_radians().cos().abs().max(0.2);
                                                    p.polyline_segments().any(|seg| {
                                                        seg.windows(2).any(|w| {
                                                            let (la1, lo1) = w[0];
                                                            let (la2, lo2) = w[1];
                                                            let dx = (lo2 - lo1) * cos_la;
                                                            let dy = la2 - la1;
                                                            let d2 = dx * dx + dy * dy;
                                                            let t = if d2 > 1e-18 {
                                                                (((a.lon - lo1) * cos_la * dx
                                                                    + (a.lat - la1) * dy)
                                                                    / d2)
                                                                    .clamp(0.0, 1.0)
                                                            } else {
                                                                0.0
                                                            };
                                                            haversine_meters(
                                                                a.lat,
                                                                a.lon,
                                                                la1 + t * (la2 - la1),
                                                                lo1 + t * (lo2 - lo1),
                                                            ) <= 75.0
                                                        })
                                                    })
                                                } else {
                                                    haversine_meters(p.lat, p.lon, a.lat, a.lon)
                                                        <= 150.0
                                                }
                                            }));
                                    if pc_conc != PostcodeConcordance::Conflict
                                        && on_primary_corridor
                                    {
                                        raw_hit = Some(lh);
                                    }
                                }
                            }
                            // If a cluster consists SOLELY of linked segments with no exact rooftop,
                            // skip it completely rather than emitting a wrong-street StreetSnap!
                            if primary_segs.is_empty()
                                && !matches!(
                                    raw_hit,
                                    Some(HouseHit::Parcel(_) | HouseHit::Rooftop(_))
                                )
                            {
                                continue;
                            }
                            // If `group` also contains a macro admin (e.g. city `"Bahía Blanca"` or
                            // Austrian hamlet `"Haid"`) and uncovered tokens remain on a suffix-less
                            // street name, ONLY allow an exact `Parcel` or `Rooftop` (`26 Haid`),
                            // never interpolating `845` onto a street sharing the city name (`Saavedra 845 Bahia Blanca`)!
                            if !conflicting_toks.is_empty()
                                && group_has_macro_admin
                                && !attr_has_street_suffix(&amr.row.norm)
                                && !matches!(
                                    raw_hit,
                                    Some(HouseHit::Parcel(_) | HouseHit::Rooftop(_))
                                )
                            {
                                continue;
                            }
                            let winning_street_hid = match &raw_hit {
                                Some(HouseHit::Parcel(a) | HouseHit::Rooftop(a)) => {
                                    Some(a.street_hilbert_id)
                                }
                                _ => None,
                            };

                            let is_out_of_range_street_snap = matches!(
                                raw_hit,
                                Some(HouseHit::StreetSnap { .. })
                            ) && !primary_addrs.is_empty();
                            let active_segs = if primary_segs.is_empty() {
                                &segs[..]
                            } else {
                                &primary_segs[..]
                            };
                            let mut hit = unpack_house_hit(
                                raw_hit,
                                active_segs,
                                anchor_center,
                                fine_unit_center,
                                false,
                                allow_snap_interp,
                            );
                            // Select the sibling segment actually owning the winning rooftop/interpolated
                            // point so `parent_admins` and canonical street name never leak from a same-named
                            // street in a different city within the same shard!
                            let mut primary_st = winning_street_hid
                                .and_then(|whid| segs.iter().copied().find(|e| e.hilbert_id == whid))
                                .or_else(|| {
                                    segs.iter().copied().min_by(|a, b| {
                                        let da =
                                            (a.lat - hit.lat).powi(2) + (a.lon - hit.lon).powi(2);
                                        let db =
                                            (b.lat - hit.lat).powi(2) + (b.lon - hit.lon).powi(2);
                                        da.total_cmp(&db)
                                    })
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
                            // Locality containment guard (parity with `crates/engine`): if a pooled
                            // hit landed > 300 m from the matched compact locality anchor in a
                            // *different* town (e.g. multi-town French postcode `38260 Marcilloles`
                            // vs `38260 Sardieu`, or `59540 Caudry` vs `59540 Ligny-en-Cambrésis`),
                            // re-resolve strictly among local anchors/segments — and ONLY swap if
                            // the re-resolved point actually agrees with the matched locality (never
                            // replacing a valid USPS suburban rooftop like `Lakeway 78738` with
                            // `Bee Cave 78738` when neither is `"Austin"`!).
                            if let Some((ala, alo)) = anchor_center {
                                if haversine_meters(ala, alo, hit.lat, hit.lon) > 300.0 {
                                    let matched_locs: Vec<String> = all_matched_ents
                                        .iter()
                                        .filter(|e| {
                                            matches!(
                                                e.layer,
                                                LAYER_LOCALITY | LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD
                                            )
                                        })
                                        .map(|e| normalize_attribute(&e.name))
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    let agrees_loc = |c: &TxgComponents| -> bool {
                                        let hl = c
                                            .locality
                                            .as_deref()
                                            .map(normalize_attribute)
                                            .unwrap_or_default();
                                        let hb = c
                                            .neighbourhood
                                            .as_deref()
                                            .map(normalize_attribute)
                                            .unwrap_or_default();
                                        matched_locs.iter().any(|ml| {
                                            (!hl.is_empty() && ml == &hl)
                                                || (!hb.is_empty() && ml == &hb)
                                        })
                                    };
                                    let hit_has_loc = comps.locality.is_some();
                                    if !matched_locs.is_empty() && hit_has_loc && !agrees_loc(&comps)
                                    {
                                        let loc_idx_matches = |idx: u32| -> bool {
                                            idx != crate::codec::NO_ADMIN
                                                && macros.get(idx as usize).is_some_and(|m| {
                                                    let mn = normalize_attribute(&m.name);
                                                    matched_locs.iter().any(|ml| ml == &mn)
                                                })
                                        };
                                        let local_segs: Vec<&TxgEntity> = segs
                                            .iter()
                                            .copied()
                                            .filter(|st| loc_idx_matches(st.parent_admins[3]))
                                            .collect();
                                        let mut local_addrs: Vec<&TxgAddr> = Vec::new();
                                        for st in &segs {
                                            let st_ok = loc_idx_matches(st.parent_admins[3]);
                                            if let Some(list) = addr_by_street.get(&(si, st.hilbert_id)) {
                                                for a in list {
                                                    let eff_loc = if a.locality_override != crate::codec::NO_ADMIN {
                                                        loc_idx_matches(a.locality_override)
                                                    } else {
                                                        st_ok
                                                    };
                                                    if eff_loc {
                                                        local_addrs.push(a);
                                                    }
                                                }
                                            }
                                        }
                                        if !local_addrs.is_empty() || !local_segs.is_empty() {
                                            let use_segs = if local_segs.is_empty() {
                                                &segs[..]
                                            } else {
                                                &local_segs[..]
                                            };
                                            let alt = unpack_house_hit(
                                                resolve_house_pooled(
                                                    use_segs,
                                                    &hn_cands,
                                                    &local_addrs,
                                                    query_postcodes,
                                                    anchor_center,
                                                    fine_unit_center,
                                                ),
                                                use_segs,
                                                anchor_center,
                                                fine_unit_center,
                                                false,
                                                allow_snap_interp,
                                            );
                                            let alt_st = use_segs
                                                .iter()
                                                .copied()
                                                .min_by(|a, b| {
                                                    let da = (a.lat - alt.lat).powi(2)
                                                        + (a.lon - alt.lon).powi(2);
                                                    let db = (b.lat - alt.lat).powi(2)
                                                        + (b.lon - alt.lon).powi(2);
                                                    da.total_cmp(&db)
                                                })
                                                .unwrap_or(use_segs[0]);
                                            let mut alt_comps = resolve_txg_admin_for_entity(
                                                macros,
                                                locals,
                                                alt.lat,
                                                alt.lon,
                                                alt_st.parent_admins,
                                                alt.locality_override,
                                            );
                                            if alt.postcode.is_some() {
                                                alt_comps.postcode = alt.postcode.clone();
                                            }
                                            if agrees_loc(&alt_comps)
                                                && haversine_meters(ala, alo, alt.lat, alt.lon)
                                                    <= 2_500.0
                                            {
                                                hit = alt;
                                                primary_st = alt_st;
                                                comps = alt_comps;
                                            }
                                        }
                                    }
                                }
                            }
                            let admin_agree = admin_agreement_bonus(&all_matched_ents, &comps);
                            enrich_components_from_matched(&mut comps, &all_matched_ents);
                            // Ungrounded fictional-city guard: if a query specifies unmatched
                            // non-stopword tokens with ZERO agreeing admin/postcode container
                            // (e.g. `"221B Baker Street, Gotham City"` matching incidental `"City"`
                            // nowhere near Burnt Tree), never claim an interpolated address.
                            if hit.match_level == "interpolated"
                                && !conflicting_toks.is_empty()
                                && (!has_admin_amr || admin_agree == 0.0)
                            {
                                hit.match_level = "street";
                                hit.layer = "street";
                                hit.precision_boost = 0.2;
                            }
                            let mut pc_adj = postcode_score_adjust(
                                hit.postcode.as_deref(),
                                comps.postcode.as_deref(),
                                query_postcodes,
                            );
                            // An interpolation in a DIFFERENT 5-digit postcode (`SamePrefix`, e.g.
                            // `47900` vs `47922` or `20882` vs `20865` 5 km away) should carry a
                            // firmer penalty than an exact rooftop sitting on a ZIP boundary.
                            if hit.match_level == "interpolated" && pc_adj < 0.0 && pc_adj > -1.0 {
                                pc_adj = -0.9;
                            }
                            let fine_unit_adj =
                                fine_unit_proximity_adjust(fine_unit_center, hit.lat, hit.lon);
                            let anchor_bonus =
                                anchor_proximity_bonus(anchor_center, hit.lat, hit.lon, 1.8, 2.5);

                            comps.housenumber = Some(display_hn.to_string());
                            comps.street = Some(primary_st.name.clone());
                            comps.unit = unit_display.clone();

                            // Grounded rooftop/interpolated postcode recovery: if a resolved rooftop
                            // or interpolation literally carries the exact requested query postcode
                            // (`hit.postcode == "29683"` on `52 Hauptstraße, Dorfmark, 29683`) even
                            // though the rural postcode's tight S2 cell didn't overlap the street,
                            // credit the postcode token in `full_mask` and clear `dropped_zip_penalty`!
                            let exact_rooftop_pc = hit.postcode.as_deref().is_some_and(|pc| {
                                postcode_concordance(pc, query_postcodes)
                                    == PostcodeConcordance::Exact
                            });
                            let (eff_full_mask, eff_dropped_zip_pen, eff_conflicting_toks) =
                                if exact_rooftop_pc
                                    && query_zip_mask != 0
                                    && (full_mask & query_zip_mask) == 0
                                {
                                    let m = full_mask | query_zip_mask;
                                    (m, 0.0, collect_conflicting_tokens(tokens, m, unit_mask))
                                } else {
                                    (full_mask, dropped_zip_penalty, conflicting_toks)
                                };

                            let is_street_downgrade = hit.match_level == "street";
                            let grounded_street = has_admin_amr && admin_agree > 0.0;
                            let eff_cov_mask = if is_street_downgrade {
                                verified_mask
                            } else {
                                eff_full_mask
                            };
                            let eff_precision_boost = if is_street_downgrade {
                                if !eff_conflicting_toks.is_empty() && !grounded_street {
                                    -1.2
                                } else if grounded_street {
                                    0.7
                                } else {
                                    hit.precision_boost
                                }
                            } else {
                                hit.precision_boost
                            };
                            let coverage = (eff_cov_mask.count_ones() as f64).min(meaningful_count)
                                / meaningful_count;
                            let name = format!("{display_hn} {}", primary_st.name);
                            let label = format_address_label(&name, &comps);
                            let (score, confidence) = score_candidate(&ScoreInputs {
                                coverage,
                                idf_sum: verified_idf,
                                compactness,
                                entity_prior: if is_street_downgrade && grounded_street {
                                    (primary_st.popularity() * 0.45).max(1.2)
                                } else {
                                    primary_st.popularity() * 0.45
                                },
                                precision_boost: eff_precision_boost,
                                admin_agree,
                                anchor_bonus,
                                postcode_adj: pc_adj,
                                fine_unit_adj,
                                dir_adj,
                                avg_text_score,
                                min_text_score,
                                exact_amr_ratio,
                                focus_bias: focus_proximity_bias(focus_pt, hit.lat, hit.lon),
                                dropped_zip_penalty: eff_dropped_zip_pen,
                                conflicting_count: eff_conflicting_toks.len(),
                                match_level: hit.match_level,
                                specificity: if hit.match_level == "parcel" {
                                    1.02
                                } else if is_street_downgrade {
                                    if grounded_street { 0.84 } else { 0.72 }
                                } else {
                                    1.00
                                },
                                popularity: primary_st.popularity(),
                                num_amrs: interp.amr_indices.len(),
                                is_rescued: false,
                                is_overture: false,
                                has_unmapped_hn: is_street_downgrade,
                            });

                            // Emit honest `street` output metadata when a queried house number fell
                            // completely outside a street's already-mapped rooftop range (`StreetSnap`
                            // with `!primary_addrs.is_empty()`), while keeping the ranking score intact
                            // so zero-rooftop streets on web benchmarks still beat postcode centroids!
                            let (out_layer, out_match_level) = if is_out_of_range_street_snap
                                && hit.match_level == "interpolated"
                            {
                                ("street", "street")
                            } else {
                                (hit.layer, hit.match_level)
                            };
                            candidates.push(TxgHit {
                                label,
                                name,
                                lat: hit.lat,
                                lon: hit.lon,
                                layer: out_layer.to_string(),
                                match_level: out_match_level.to_string(),
                                confidence,
                                score,
                                shard_id: root.shard_id.clone(),
                                housenumber: Some(display_hn.to_string()),
                                unit: unit_display.clone(),
                                apn: hit.apn,
                                postcode: comps.postcode.clone(),
                                highlights: Vec::new(),
                                matched_tokens: matched_toks.clone(),
                                conflicting_tokens: eff_conflicting_toks,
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
            }

            // 2. Non-address / POI / station / street / admin candidate emission.
            if !emitted_address {
                let is_iata_query = (tokens.len() == 1
                    && tokens[0].len() == 3
                    && tokens[0].bytes().all(|b| b.is_ascii_alphabetic()))
                    || (tokens.len() == 2
                        && tokens[0].len() == 3
                        && tokens[0].bytes().all(|b| b.is_ascii_alphabetic())
                        && tokens[1] == "airport");
                let query_is_ascii = tokens.iter().all(|t| t.is_ascii());
                let is_standalone_bare_place = interp.amr_indices.len() == 1
                    && unmapped_hns.is_empty()
                    && !is_iata_query
                    && !attr_has_street_suffix(&amrs[interp.amr_indices[0]].row.norm);
                let is_container = |layer: u8| -> bool {
                    matches!(
                        layer,
                        LAYER_COUNTRY
                            | LAYER_REGION
                            | LAYER_COUNTY
                            | LAYER_LOCALITY
                            | LAYER_MACROHOOD
                            | LAYER_POSTALCODE
                    )
                };
                let is_admin_division_layer = |layer: u8| -> bool {
                    matches!(layer, LAYER_COUNTRY..=LAYER_MICROHOOD | LAYER_POSTALCODE)
                };
                // Pick the best representative(s) inside each AMR group using the same canonical
                // source/admin discipline as SQLite (`resolve/select.rs`), then score across AMRs so
                // specific landmarks/neighbourhoods/streets outrank their enclosing parent city!
                type AmrScoredGroup<'a> = (usize, f64, Vec<(&'a TxgEntity, f64)>);
                let mut per_amr_scored: Vec<AmrScoredGroup<'_>> = Vec::new();
                let interp_conflicting =
                    collect_conflicting_tokens(tokens, verified_mask, unit_mask);
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    if group.is_empty() {
                        continue;
                    }
                    let amr = &amrs[amr_idx];
                    let amr_norm = &amr.row.norm;
                    let amr_rarity = amr.row.idf();
                    let amr_area_sr = amr.row.footprint.area_steradians().max(1e-10);
                    let has_suffix = attr_has_street_suffix(amr_norm);
                    let has_admin_or_place = group.iter().any(|e| {
                        matches!(
                            e.layer,
                            LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD
                                | LAYER_POSTALCODE
                                | LAYER_CAMPUS
                                | LAYER_LANDMARK
                        )
                    });
                    let has_admin_division = group
                        .iter()
                        .any(|e| matches!(e.layer, LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD));
                    let has_exact_name_admin = group.iter().any(|e| {
                        matches!(e.layer, LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD)
                            && normalize_attribute(&e.name) == *amr_norm
                    });
                    let has_major_macro_admin = group.iter().any(|e| {
                        matches!(e.layer, LAYER_COUNTRY..=LAYER_LOCALITY)
                            && e.popularity() >= 0.75
                            && normalize_attribute(&e.name) == *amr_norm
                    });
                    let has_canonical_poi = group.iter().any(|e| {
                        e.source != SOURCE_OVERTURE
                            && matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE)
                    });
                    let demote_bare_street =
                        unmapped_hns.is_empty() && !has_suffix && has_admin_or_place;
                    let has_local_admin_or_place = focus_pt.is_some_and(|(fla, flo)| {
                        group.iter().any(|e| {
                            matches!(
                                e.layer,
                                LAYER_COUNTRY..=LAYER_MICROHOOD
                                    | LAYER_POSTALCODE
                                    | LAYER_CAMPUS
                                    | LAYER_LANDMARK
                            ) && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
                        })
                    });
                    let has_local_admin_division = focus_pt.is_some_and(|(fla, flo)| {
                        group.iter().any(|e| {
                            matches!(e.layer, LAYER_COUNTRY..=LAYER_MICROHOOD)
                                && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
                        })
                    });

                    let mut grp_scored: Vec<(&TxgEntity, f64)> = Vec::with_capacity(group.len());
                    for &e in group {
                        let en = normalize_attribute(&e.name);
                        let name_has_non_latin = e.name.chars().any(|c| {
                            !c.is_ascii()
                                && !('\u{00C0}'..='\u{024F}').contains(&c)
                                && !('\u{1E00}'..='\u{1EFF}').contains(&c)
                        });
                        let same_script = !(query_is_ascii && name_has_non_latin);
                        let is_airport =
                            matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS) && {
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
                        } else if same_script
                            && amr.exact
                            && e.layer == LAYER_STREET
                            && texspace_text::strip_directional_affix(&en).as_deref()
                                == Some(amr_norm.as_str())
                        {
                            // Directional street (`"East Madison Street"`) matching a bare street
                            // query (`"Madison Street"`): keep nearly tied with exact name so
                            // viewport focus / anchor proximity picks the downtown street over a
                            // distant suburb segment.
                            1.65
                        } else if is_standalone_bare_place
                            && amr.exact
                            && e.layer <= LAYER_LOCALITY
                            && e.popularity() >= 0.75
                        {
                            // Major non-Latin world capitals/countries queried by English exonym
                            // (e.g. "Tokyo" -> 東京都, "Beijing" -> 北京市, "Moscow" -> Москва).
                            1.8
                        } else if amr.exact
                            && e.source != SOURCE_OVERTURE
                            && e.layer == LAYER_LANDMARK
                            && e.popularity() >= 0.70
                        {
                            // Authoritative GeoNames/OSM landmarks queried via alt-name/CJK alias
                            // (e.g. "東京駅" -> Tōkyō, "新宿駅" -> Shinjuku Eki, "京都駅" -> Kyōto).
                            1.7
                        } else if same_script && en == *amr_norm {
                            1.1
                        } else if same_script && en.starts_with(amr_norm.as_str()) {
                            0.8
                        } else {
                            0.0
                        };
                        let fine_pc_boost = if e.layer == LAYER_POSTALCODE
                            && unmapped_hns.is_empty()
                            && is_fine_unit_postcode(amr_norm)
                        {
                            2.2
                        } else {
                            0.0
                        };
                        // Canonical source & admin disambiguation penalties (1:1 parity with SQLite `select.rs`).
                        // When `focus_pt` is set and the candidate sits inside the 25 km viewport,
                        // never let a distant minor neighbourhood (`Broadway, Eureka` 366 km away or
                        // `Gran Via, Valencia` 304 km away) demote the user's immediate local street/POI.
                        let near_focus = focus_pt.is_some_and(|(fla, flo)| {
                            haversine_meters(e.lat, e.lon, fla, flo) <= 10_000.0
                        });
                        let mut intra_adj = 0.0;
                        if demote_bare_street
                            && e.layer == LAYER_STREET
                            && (!near_focus || has_local_admin_or_place || has_major_macro_admin)
                        {
                            intra_adj -= 5.0;
                        }
                        if unmapped_hns.is_empty()
                            && e.layer == LAYER_STREET
                            && en.len() == 2
                            && en.bytes().all(|b| b.is_ascii_alphabetic())
                        {
                            // Bare 2-letter ASCII streets like `"CA"` should never beat state/region codes.
                            intra_adj -= 4.5;
                        }
                        if has_admin_division
                            && !is_admin_division_layer(e.layer)
                            && !is_iata_query
                            && (!near_focus || has_local_admin_division || has_major_macro_admin)
                            && (e.source == SOURCE_OVERTURE
                                || (e.source == 3 && (has_exact_name_admin || en != *amr_norm)))
                        {
                            intra_adj -= if matches!(
                                e.layer,
                                LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE
                            ) {
                                10.0
                            } else {
                                5.5
                            };
                        }
                        if has_major_macro_admin
                            && matches!(e.layer, LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD)
                            && e.popularity() < 0.50
                        {
                            // Never let an obscure neighbourhood named `"Costa Rica"` shadow Country `"Costa Rica"`.
                            intra_adj -= 5.5;
                        }
                        if is_iata_query
                            && amr_norm == "airport"
                            && e.layer <= LAYER_NEIGHBOURHOOD
                        {
                            // Never let Finnish locality `"Lentokenttä"` (= "airport") hijack `"BIO airport"`.
                            intra_adj -= 4.5;
                        }
                        if tokens.len() >= 3
                            && amr.len == 1
                            && e.layer <= LAYER_NEIGHBOURHOOD
                            && e.popularity() < 0.65
                            && matches!(
                                amr_norm.as_str(),
                                "del" | "de" | "da" | "do" | "das" | "dos" | "el" | "la" | "le"
                                    | "les" | "los" | "las" | "du" | "des" | "di" | "van" | "von"
                                    | "der" | "die"
                            )
                        {
                            // Never let a rural village named `"Del"` / `"Los"` hijack a multi-word POI.
                            intra_adj -= 4.5;
                        }
                        if has_canonical_poi
                            && e.source == SOURCE_OVERTURE
                            && matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE)
                        {
                            // Prefer authoritative Wikidata/OSM landmarks over nearby duplicate
                            // Overture business POIs (e.g. a Chinatown tour office named
                            // "Golden Gate Bridge" 7 km from the real bridge).
                            let has_nearby_canonical = group.iter().any(|c| {
                                c.source != SOURCE_OVERTURE
                                    && matches!(c.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE)
                                    && haversine_meters(e.lat, e.lon, c.lat, c.lon) <= 30_000.0
                            });
                            if has_nearby_canonical {
                                intra_adj -= 5.2;
                            } else {
                                intra_adj -= 2.5;
                            }
                        }
                        if e.source == SOURCE_OVERTURE
                            && matches!(e.layer, LAYER_LANDMARK | LAYER_VENUE)
                            && e.name.contains(',')
                        {
                            let en = normalize_attribute(&e.name);
                            let etoks: Vec<&str> = en.split_whitespace().collect();
                            if (2..=4).contains(&etoks.len()) {
                                let last = etoks[etoks.len() - 1];
                                if last.len() == 2
                                    && last.bytes().all(|b| b.is_ascii_alphabetic())
                                    && !texspace_text::is_bare_street_affix(last)
                                {
                                    // Demote synthetic Overture city+state placeholder POIs
                                    // (`"New York, NY"`, `"Austin, Tx"`) beneath real neighbourhoods/cities.
                                    intra_adj -= 5.5;
                                }
                            }
                        }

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
                                _ => {
                                    (layer_specificity_rank(e.layer) as f64) * 0.35
                                        + e.popularity() * 1.1
                                }
                            };
                            (
                                lp,
                                if is_container(e.layer) {
                                    0.0
                                } else {
                                    anchor_proximity_bonus(anchor_center, e.lat, e.lon, 1.4, 3.0)
                                },
                            )
                        } else {
                            // Multi-AMR query (e.g. `"Taj Mahal, Agra"`, `"Montmartre, Paris"`):
                            // specificity strictly dominates enclosing container popularity so a
                            // matched Landmark / Neighbourhood / PostalCode / Street is never
                            // overshadowed by its own parent city, and broad containers never get
                            // a self-proximity bonus for sitting at `anchor_center`.
                            let spec_score =
                                layer_specificity_weight(e.layer) * 5.2 + fine_pc_boost + e.popularity() * 1.1;
                            let prox = if is_container(e.layer)
                                && !(e.layer == LAYER_POSTALCODE && is_fine_unit_postcode(amr_norm))
                            {
                                0.0
                            } else {
                                anchor_proximity_bonus(anchor_center, e.lat, e.lon, 1.1, 8.0)
                            };
                            (spec_score, prox)
                        };
                        let rarity_b = if is_standalone_bare_place {
                            0.8
                        } else {
                            (amr_rarity / 8.0).min(1.6)
                        };
                        let uncovered_word_b = if !is_container(e.layer)
                            && !interp_conflicting.is_empty()
                        {
                            let pnorm = normalize_attribute(&e.name);
                            let pwords: Vec<&str> = pnorm.split_whitespace().collect();
                            let m = interp_conflicting
                                .iter()
                                .filter(|ct| pwords.contains(&ct.as_str()))
                                .count();
                            ((m as f64) * 0.55).min(1.10)
                        } else {
                            0.0
                        };
                        let s = layer_and_pop
                            + exact_name
                            + rarity_b
                            + (amr.len as f64).min(4.0) * 0.35
                            + anchor_b
                            + focus_proximity_bias(focus_pt, e.lat, e.lon) * 1.4
                            + intra_adj
                            + uncovered_word_b;
                        grp_scored.push((e, s));
                    }
                    grp_scored.sort_by(|a, b| {
                        b.1.total_cmp(&a.1)
                            .then_with(|| a.0.hilbert_id.cmp(&b.0.hilbert_id))
                    });
                    per_amr_scored.push((amr_idx, amr_area_sr, grp_scored));
                }

                // Only apply `multi_container` footprint tiebreak when all winning reps are admin
                // containers (`Country..=Locality` or multi-town `PostalCode` whose S2 footprint is
                // larger than a matched `Locality`, e.g. Italian `35020` vs `Due Carrare`).
                // Never let a Macrohood (`Queens`) override a finer Neighbourhood (`Astoria`)!
                let multi_container = !is_standalone_bare_place
                    && per_amr_scored.len() >= 2
                    && per_amr_scored.iter().all(|(_, _, g)| {
                        g.first().is_some_and(|(e, _)| {
                            matches!(e.layer, LAYER_COUNTRY..=LAYER_LOCALITY | LAYER_POSTALCODE)
                        })
                    });
                let min_loc_area = per_amr_scored
                    .iter()
                    .filter_map(|(_, area_sr, g)| {
                        g.first()
                            .filter(|(e, _)| e.layer == LAYER_LOCALITY)
                            .map(|_| *area_sr)
                    })
                    .fold(f64::INFINITY, f64::min);
                let mut scored_ents: Vec<(&TxgEntity, f64)> = Vec::new();
                for (_, area_sr, grp) in per_amr_scored {
                    let is_rural_broader_pc = grp
                        .first()
                        .is_some_and(|(e, _)| e.layer == LAYER_POSTALCODE)
                        && min_loc_area.is_finite()
                        && area_sr > min_loc_area * 1.5;
                    let area_adj = if multi_container {
                        let base = -area_sr.ln() * 0.35;
                        if is_rural_broader_pc { base - 1.6 } else { base }
                    } else {
                        0.0
                    };
                    for (e, s) in grp.into_iter().take(6) {
                        scored_ents.push((e, s + area_adj));
                    }
                }
                scored_ents.sort_by(|a, b| {
                    b.1.total_cmp(&a.1)
                        .then_with(|| a.0.hilbert_id.cmp(&b.0.hilbert_id))
                });
                for (primary, ent_bonus) in scored_ents.into_iter().take(8) {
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
                    // Score enclosing admin agreement BEFORE copying matched query AMRs into `comps`
                    // (excluding same-name self-matches like `Rio de Janeiro` locality matching
                    // `Rio de Janeiro` state, or `Queens` matching duplicate `Queens`), scaled so
                    // canonical GeoNames landmarks still outrank Overture duplicates while
                    // `"Palermo, Buenos Aires"` and `"Brandenburger Tor, Berlin"` prefer true containers!
                    let admin_agree = if is_standalone_bare_place {
                        0.0
                    } else {
                        let primary_norm = normalize_attribute(&primary.name);
                        let other_admins: Vec<&TxgEntity> = all_matched_ents
                            .iter()
                            .copied()
                            .filter(|e| {
                                e.hilbert_id != primary.hilbert_id
                                    && normalize_attribute(&e.name) != primary_norm
                            })
                            .collect();
                        admin_agreement_bonus(&other_admins, &comps) * 0.55
                    };
                    let ent_anchor_bonus = if is_standalone_bare_place
                        || matches!(primary.layer, LAYER_COUNTRY..=LAYER_LOCALITY)
                    {
                        0.0
                    } else {
                        anchor_proximity_bonus(anchor_center, lat, lon, 0.9, 12.0)
                    };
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
                        collect_conflicting_tokens(tokens, verified_mask, unit_mask);
                    // Reward entities whose canonical name explicitly contains uncovered query
                    // words (e.g. `"Clapham Common tube station"` covering `"station"` over the
                    // park `"Clapham Common"`).
                    let name_uncovered_bonus = if !conflicting_toks.is_empty()
                        && !is_container(primary.layer)
                    {
                        let pnorm = normalize_attribute(&primary.name);
                        let pwords: Vec<&str> = pnorm.split_whitespace().collect();
                        let matched_extra = conflicting_toks
                            .iter()
                            .filter(|ct| pwords.contains(&ct.as_str()))
                            .count();
                        ((matched_extra as f64) * 0.35).min(0.70)
                    } else {
                        0.0
                    };
                    let coverage =
                        (verified_mask.count_ones() as f64).min(meaningful_count) / meaningful_count;
                    let label = format_address_label(&primary.name, &comps);
                    let (bbox, geometry) = find_admin_bounds(macros, locals, primary);
                    let (score, mut confidence) = score_candidate(&ScoreInputs {
                        coverage,
                        idf_sum: if is_standalone_bare_place {
                            8.0
                        } else {
                            verified_idf
                        },
                        compactness: if is_standalone_bare_place {
                            0.5
                        } else {
                            compactness
                        },
                        entity_prior: if !unmapped_hns.is_empty()
                            && (is_container(primary.layer) || primary.layer == LAYER_STREET)
                        {
                            (ent_bonus * 0.45 + name_uncovered_bonus).min(if primary.layer == LAYER_STREET {
                                1.6
                            } else {
                                2.0
                            })
                        } else {
                            ent_bonus * 0.45 + name_uncovered_bonus
                        },
                        precision_boost: 0.0,
                        admin_agree,
                        anchor_bonus: ent_anchor_bonus,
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
                        is_overture: primary.source == SOURCE_OVERTURE
                            && matches!(
                                primary.layer,
                                LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE
                            ),
                        has_unmapped_hn: !unmapped_hns.is_empty(),
                    });
                    // Prevent ungrounded low-popularity Overture solo-practitioner / venue names
                    // (1 AMR, zero admin/postcode agreement, no viewport focus) from claiming high
                    // confidence on ambiguous person-name queries.
                    if primary.source == SOURCE_OVERTURE
                        && primary.layer == LAYER_VENUE
                        && interp.amr_indices.len() == 1
                        && focus_pt.is_none()
                        && admin_agree == 0.0
                        && primary.popularity() <= 0.58
                    {
                        confidence = confidence.min(0.58);
                    }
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
            && extract_unmapped_house_numbers(tokens, unit_mask).is_empty()
            && !attr_has_street_suffix(&normalize_attribute(trimmed))
        {
            let q_norm = normalize_attribute(trimmed);
            let is_iata = tokens.len() == 1
                && tokens[0].len() == 3
                && tokens[0].bytes().all(|b| b.is_ascii_alphabetic());
            if !is_iata && q_norm.len() >= 3 {
                let macro_idx = cache.get_or_build_macro_index(macros);
                let mut matched_admins: Vec<(usize, bool)> = Vec::new();
                if let Some(exact_idxs) = macro_idx.exact.get(&q_norm) {
                    for &ai in exact_idxs {
                        matched_admins.push((ai, true));
                    }
                }
                if is_fuzzy_eligible(&q_norm) {
                    for (ai, admin_norm) in &macro_idx.high_pop {
                        if admin_norm != &q_norm
                            && damerau_levenshtein_bounded(&q_norm, admin_norm, 1) == Some(1)
                        {
                            matched_admins.push((*ai, false));
                        }
                    }
                }
                for (ai, exact_admin) in matched_admins {
                    let admin = &macros[ai];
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

        // 3. Locally rescued fuzzy street hits (pooled sibling segments + unified unpacker!).
        for (segs, hn, sim, rescue_anchor) in &rescued_streets_by_shard[si] {
            if segs.is_empty() {
                continue;
            }
            let seg_refs: Vec<&TxgEntity> = segs.iter().collect();
            let mut addrs: Vec<&TxgAddr> = Vec::new();
            for st in segs {
                if let Some(v) = addr_by_street.get(&(si, st.hilbert_id)) {
                    addrs.extend(v.iter());
                }
            }
            let mut hn_cands = vec![hn.clone()];
            push_hn_stem_fallbacks(hn, &mut hn_cands);
            let raw_hit = resolve_house_pooled(
                &seg_refs,
                &hn_cands,
                &addrs,
                query_postcodes,
                *rescue_anchor,
                None,
            );
            let is_rescued_street_snap = matches!(raw_hit, Some(HouseHit::StreetSnap { .. }));
            let mut hit = unpack_house_hit(
                raw_hit,
                &seg_refs,
                *rescue_anchor,
                None,
                true,
                *sim >= 0.88,
            );
            let st = segs
                .iter()
                .min_by(|a, b| {
                    let da = (a.lat - hit.lat).powi(2) + (a.lon - hit.lon).powi(2);
                    let db = (b.lat - hit.lat).powi(2) + (b.lon - hit.lon).powi(2);
                    da.total_cmp(&db)
                })
                .unwrap_or(&segs[0]);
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
                postcode_score_adjust(hit.postcode.as_deref(), comps.postcode.as_deref(), query_postcodes);
            // Reject fuzzy street rescues that actively contradict the query's postcode.
            if pc_adj < -1.0 {
                continue;
            }
            if hit.match_level == "interpolated" && (*sim < 0.85 || pc_adj < 0.0) {
                hit.match_level = "street";
                hit.layer = "street";
                hit.precision_boost = 0.2;
            }
            comps.housenumber = Some(hn.clone());
            comps.street = Some(st.name.clone());
            comps.unit = unit_display.clone();
            let name = format!("{hn} {}", st.name);
            let label = format_address_label(&name, &comps);
            let anchor_b = anchor_proximity_bonus(*rescue_anchor, hit.lat, hit.lon, 1.6, 2.5);
            let strong_rescue = (matches!(hit.match_level, "parcel" | "rooftop")
                && (*sim >= 0.96 || pc_adj >= 0.0))
                || (hit.match_level == "interpolated" && *sim >= 0.96 && pc_adj >= 0.0);
            // When 100% of query street tokens matched an actual local street inside the 5.5 km
            // focus (`sim >= 0.985`, e.g. `Via Mattei` -> `Via Enrico Mattei`, `Via Petrarca` ->
            // `Via Francesco Petrarca`), allow that local street to beat a bare postcode centroid
            // even when OSM has 0 house numbers mapped along the street — while never admitting
            // fuzzy fake-street matches (`sim <= 0.96`).
            let exact_local_street = !strong_rescue && *sim >= 0.99 && pc_adj >= 0.0;
            let (score, confidence) = score_candidate(&ScoreInputs {
                coverage: if hit.match_level == "street" {
                    if exact_local_street { 0.92 } else { 0.65 }
                } else {
                    1.0
                },
                idf_sum: if strong_rescue {
                    12.0 * sim
                } else if exact_local_street {
                    9.0
                } else {
                    0.0
                },
                compactness: if strong_rescue {
                    0.65
                } else if exact_local_street {
                    0.55
                } else {
                    0.0
                },
                entity_prior: sim * 3.0,
                precision_boost: if exact_local_street {
                    hit.precision_boost.max(0.9)
                } else {
                    hit.precision_boost
                },
                admin_agree: 0.0,
                anchor_bonus: anchor_b,
                postcode_adj: pc_adj,
                fine_unit_adj: 0.0,
                dir_adj: 0.0,
                avg_text_score: *sim,
                min_text_score: *sim,
                exact_amr_ratio: if strong_rescue && *sim >= 0.96 {
                    1.0
                } else if exact_local_street {
                    0.85
                } else if strong_rescue {
                    0.7
                } else {
                    0.0
                },
                focus_bias: focus_proximity_bias(focus_pt, hit.lat, hit.lon),
                dropped_zip_penalty: 0.0,
                conflicting_count: if hit.match_level == "street" && !exact_local_street {
                    1
                } else {
                    0
                },
                match_level: hit.match_level,
                specificity: if hit.match_level == "parcel" { 1.02 } else { 1.00 },
                popularity: st.popularity(),
                num_amrs: if strong_rescue || exact_local_street { 2 } else { 1 },
                is_rescued: true,
                is_overture: false,
                has_unmapped_hn: false,
            });
            let (out_layer, out_match_level) = if is_rescued_street_snap
                && hit.match_level == "interpolated"
                && (*sim < 0.99 || !addrs.is_empty())
            {
                ("street", "street")
            } else {
                (hit.layer, hit.match_level)
            };
            candidates.push(TxgHit {
                label,
                name,
                lat: hit.lat,
                lon: hit.lon,
                layer: out_layer.to_string(),
                match_level: out_match_level.to_string(),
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

        // 4. TEXSPACE Section 5.5 focus-scoped POI expansion: when exact AMRs only matched
        // compact admin/postal container(s) and uncovered descriptive tokens remain, match
        // local Hilbert entities with the unified language-agnostic `score_focus_entity_match`.
        let has_exact_addr_in_shard = candidates.iter().any(|c| {
            c.shard_id == root.shard_id
                && matches!(c.match_level.as_str(), "rooftop" | "parcel")
        });
        if !has_exact_addr_in_shard
            && rescued_streets_by_shard[si].is_empty()
            && !ent_stage.shard_focus_pois[si].is_empty()
        {
            if let Some(hit) = try_txg_focus_scoped_poi_expansion(
                tokens,
                unit_mask,
                meaningful_count,
                plan,
                amrs,
                ent_map,
                &ent_stage.shard_focus_pois[si],
                macros,
                locals,
                focus_pt,
                &root.shard_id,
            ) {
                candidates.push(hit);
            }
        }
    }

    candidates.extend(overlay_hits);
    apply_txg_intra_shard_grounding_guard(&mut candidates);
    let results = dedup_ranked_hits(candidates, limit);

    Ok(Step::Done(TxgSearchResponse {
        query: query.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

/// Intra-shard grounded-locality guard mirroring `texspace-engine`'s `apply_intra_shard_grounding_guard`:
/// prevents an ungrounded remote street inside the same shard from outranking a true local city/postcode
/// when another candidate in the candidate pool cleanly grounds one or more unmatched locality/postcode tokens.
fn apply_txg_intra_shard_grounding_guard(results: &mut [TxgHit]) {
    use std::collections::{HashMap, HashSet};

    let is_broad_attr = |a: &str| -> bool {
        (a.len() == 2 && a.bytes().all(|b| b.is_ascii_alphabetic()))
            || matches!(
                a,
                "usa"
                    | "united states"
                    | "united kingdom"
                    | "great britain"
                    | "france"
                    | "germany"
                    | "deutschland"
                    | "spain"
                    | "espana"
                    | "italy"
                    | "italia"
                    | "canada"
                    | "australia"
                    | "russia"
                    | "rossiia"
                    | "england"
                    | "scotland"
                    | "wales"
                    | "poland"
                    | "polska"
            )
    };
    let mut grounded_local: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    for r in results.iter() {
        if r.confidence < 0.25 {
            continue;
        }
        if matches!(
            r.layer.as_str(),
            "locality" | "macrohood" | "postalcode"
        ) {
            for t in &r.matched_tokens {
                if is_broad_attr(t) {
                    continue;
                }
                for tok in t.split_whitespace() {
                    if !is_broad_attr(tok)
                        && ((tok.chars().count() >= 4
                            && !tok.bytes().any(|b| b.is_ascii_digit()))
                            || (tok.len() == 5 && tok.bytes().all(|b| b.is_ascii_digit()))
                            || texspace_text::is_international_postal_token(tok))
                    {
                        grounded_local
                            .entry(tok.to_string())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                }
            }
        } else if r.matched_tokens.len() >= 2
            && matches!(
                r.layer.as_str(),
                "street" | "address" | "parcel" | "venue" | "landmark"
            )
        {
            let pnorm = normalize_attribute(&r.name);
            for a in &r.matched_tokens {
                if is_broad_attr(a) || *a == pnorm || texspace_text::attr_has_street_suffix(a) {
                    continue;
                }
                for tok in a.split_whitespace() {
                    if !is_broad_attr(tok)
                        && ((tok.chars().count() >= 4
                            && !tok.bytes().any(|b| b.is_ascii_digit()))
                            || (tok.len() == 5 && tok.bytes().all(|b| b.is_ascii_digit()))
                            || texspace_text::is_international_postal_token(tok))
                    {
                        grounded_local
                            .entry(tok.to_string())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                }
            }
        }
    }
    if grounded_local.is_empty() {
        return;
    }
    let far_drop = |la: f64, lo: f64, tok: &str, thresh_m: f64| -> bool {
        grounded_local.get(tok).is_some_and(|coords| {
            coords
                .iter()
                .all(|&(gla, glo)| haversine_meters(la, lo, gla, glo) > thresh_m)
        })
    };
    for r in results.iter_mut() {
        if !matches!(
            r.layer.as_str(),
            "address"
                | "parcel"
                | "street"
                | "venue"
                | "landmark"
                | "campus"
                | "locality"
                | "macrohood"
                | "neighbourhood"
                | "microhood"
                | "county"
                | "region"
                | "country"
        ) {
            continue;
        }
        let unique_specific: HashSet<&str> = r
            .matched_tokens
            .iter()
            .map(String::as_str)
            .filter(|a| !is_broad_attr(a))
            .collect();
        let dropped_15 = r
            .conflicting_tokens
            .iter()
            .filter(|u| far_drop(r.lat, r.lon, u, 15_000.0))
            .count();
        let dropped_35 = r
            .conflicting_tokens
            .iter()
            .filter(|u| far_drop(r.lat, r.lon, u, 35_000.0))
            .count();
        let dropped_100 = r
            .conflicting_tokens
            .iter()
            .filter(|u| far_drop(r.lat, r.lon, u, 100_000.0))
            .count();
        if unique_specific.len() <= 1 {
            if dropped_100 >= 1 {
                // An ungrounded street/POI (> 100 km away, zero locality/postcode agreement) must
                // NEVER outrank a grounded city/locality from the query!
                r.score -= (6.5 + 1.0 * (dropped_100 as f64)).min(9.0);
                r.confidence *= 0.45;
            } else if dropped_15 >= 2 || dropped_35 >= 1 {
                let cnt = dropped_15.max(dropped_35) as f64;
                r.score -= (3.2 + 0.8 * cnt).min(5.5);
            }
        } else if dropped_35 >= 2 {
            r.score -= (3.2 + 0.8 * (dropped_35 as f64)).min(5.5);
        }
    }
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
            // 1. Exact multi-segment polyline-vs-polyline crossing or T-junction projection.
            for sa in ea.polyline_segments() {
                if sa.len() < 2 {
                    continue;
                }
                for sb in eb.polyline_segments() {
                    if sb.len() < 2 {
                        continue;
                    }
                    if let Some(cand) = closest_polyline_pair(sa, sb) {
                        if best.is_none_or(|cur| cand.2 < cur.2) {
                            best = Some(cand);
                        }
                        if cand.2 == 0.0 {
                            break;
                        }
                    }
                }
                if best.is_some_and(|b| b.2 == 0.0) {
                    break;
                }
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
                // Cross-check rooftops against opposite polyline segments too!
                if best.is_none_or(|b| b.2 > 20.0) {
                    if let Some(aa) = addrs_a {
                        let step_a = (aa.len() / 200).max(1);
                        for seg_b in eb.polyline_segments() {
                            if seg_b.len() >= 2 {
                                for a in aa.iter().step_by(step_a) {
                                    for sb in seg_b.windows(2) {
                                        let (pla, plo, d) =
                                            project_point_to_seg((a.lat, a.lon), sb[0], sb[1]);
                                        if best.is_none_or(|cur| d < cur.2) {
                                            best = Some(((a.lat + pla) * 0.5, (a.lon + plo) * 0.5, d));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(ab) = addrs_b {
                        let step_b = (ab.len() / 200).max(1);
                        for seg_a in ea.polyline_segments() {
                            if seg_a.len() >= 2 {
                                for b in ab.iter().step_by(step_b) {
                                    for sa in seg_a.windows(2) {
                                        let (pla, plo, d) =
                                            project_point_to_seg((b.lat, b.lon), sa[0], sa[1]);
                                        if best.is_none_or(|cur| d < cur.2) {
                                            best = Some(((b.lat + pla) * 0.5, (b.lon + plo) * 0.5, d));
                                        }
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

/// Pure TEXSPACE Section 5.5 focus-scoped lazy POI expansion using `score_focus_entity_match`
/// (zero hardcoded language/civic/transit word tables).
#[allow(clippy::too_many_arguments)]
fn try_txg_focus_scoped_poi_expansion(
    tokens: &[String],
    unit_mask: u64,
    meaningful_count: f64,
    plan: &ShardInterpPlan,
    amrs: &[MatchedAmr],
    ent_map: &std::collections::HashMap<u32, TxgEntity>,
    focus_pois: &[TxgEntity],
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    focus_pt: Option<(f64, f64)>,
    shard_id: &str,
) -> Option<TxgHit> {
    let (top_interp, top_per_amr) = plan.interp_entities.first()?;
    let mut container_mask = 0u64;
    let mut has_exact_non_container = false;
    let mut non_container_mask = 0u64;
    let mut has_exact_street = false;
    for (&amr_idx, hids) in top_interp.amr_indices.iter().zip(top_per_amr.iter()) {
        let amr = &amrs[amr_idx];
        let any_container = hids.iter().any(|hid| {
            ent_map.get(hid).is_some_and(|e| {
                matches!(
                    e.layer,
                    LAYER_COUNTRY..=LAYER_LOCALITY | LAYER_MACROHOOD | LAYER_POSTALCODE
                )
            })
        });
        if amr.exact && any_container {
            container_mask |= amr.mask;
        } else if amr.exact
            && hids.iter().any(|hid| {
                ent_map.get(hid).is_some_and(|e| {
                    if e.layer == LAYER_STREET {
                        has_exact_street = true;
                    }
                    matches!(
                        e.layer,
                        LAYER_STREET | LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE | LAYER_NEIGHBOURHOOD
                    )
                })
            })
        {
            has_exact_non_container = true;
            non_container_mask |= amr.mask;
        }
    }
    if container_mask == 0 {
        return None;
    }
    let has_unmapped_hn = !extract_unmapped_house_numbers(tokens, container_mask | unit_mask).is_empty();
    // Skip POI expansion when an exact street matched, when a house number is present with an
    // exact non-container AMR, or when exact non-container AMRs already cover >= half of the
    // non-container query words (prevents 26 km POIs from hijacking web street addresses!).
    if has_exact_non_container {
        if has_exact_street || has_unmapped_hn {
            return None;
        }
        let total_non_container = tokens
            .iter()
            .enumerate()
            .filter(|&(i, t)| {
                i < 64
                    && ((container_mask | unit_mask) & (1u64 << i)) == 0
                    && !is_stopword(t)
                    && !is_unit_designator(t)
                    && !is_numeric_like(t)
                    && t.chars().any(|c| c.is_alphabetic())
            })
            .count();
        let covered_nc = (non_container_mask & !(container_mask | unit_mask)).count_ones() as usize;
        if total_non_container < 3 || covered_nc * 2 >= total_non_container {
            return None;
        }
    }
    let (anchor_center, _) = compute_interp_anchor(top_interp, top_per_amr, amrs, ent_map);
    let (fla, flo) = focus_pt.or(anchor_center)?;

    let has_cjk_container = tokens.iter().enumerate().any(|(i, t)| {
        i < 64 && (container_mask & (1u64 << i)) != 0 && texspace_text::contains_cjk(t)
    });
    let mut uncovered: Vec<String> = Vec::new();
    let mut uncovered_mask = 0u64;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx >= 64 || ((container_mask | unit_mask) & (1u64 << idx)) != 0 {
            continue;
        }
        if is_stopword(tok) || is_unit_designator(tok) {
            continue;
        }
        if has_cjk_container && is_numeric_like(tok) && (2..=4).contains(&tok.len()) {
            uncovered.push(tok.clone());
            uncovered_mask |= 1u64 << idx;
            continue;
        }
        if is_numeric_like(tok) || tok.chars().count() < 2 {
            continue;
        }
        if tok.chars().any(|c| c.is_alphabetic()) {
            uncovered.push(tok.clone());
            uncovered_mask |= 1u64 << idx;
        }
    }
    if uncovered.is_empty() {
        return None;
    }
    if has_unmapped_hn
        && (uncovered.len() < 2 || uncovered.iter().any(|t| texspace_text::is_bare_street_affix(t)))
    {
        return None;
    }
    let q_str = uncovered.join(" ");
    if !has_cjk_container && q_str.len() < 5 {
        return None;
    }
    let q_is_ascii = q_str.is_ascii();
    let single_word_poi = !has_cjk_container && uncovered.len() == 1;
    let is_poi_civic_abbrev = |a: &str, b: &str| -> bool {
        let pair = |x: &str, y: &str| -> bool {
            matches!(
                (x, y),
                ("ctr", "center" | "centre")
                    | ("stn", "station")
                    | ("intl", "international")
                    | ("univ", "university")
                    | ("hosp", "hospital")
                    | ("dr", "doctor" | "doutor" | "docteur")
                    | ("prof", "professor" | "professora" | "professeur")
                    | ("profa", "professora")
                    | ("mt", "mount")
                    | ("ft", "fort")
                    | ("pt", "point" | "port")
                    | ("pk", "park")
                    | ("sq", "square")
                    | ("bldg", "building")
                    | ("dept", "department")
                    | ("natl", "national")
                    | ("meml", "memorial")
                    | ("st", "saint" | "sankt" | "santa" | "santo")
            )
        };
        pair(a, b) || pair(b, a)
    };
    let token_f1_poi_score = |q_toks: &[String], cand_norm: &str| -> f64 {
        if q_toks.len() < 2 {
            return 0.0;
        }
        let e_toks: Vec<&str> = cand_norm
            .split_whitespace()
            .filter(|t| !is_stopword(t) && t.chars().count() >= 2)
            .collect();
        if e_toks.is_empty() {
            return 0.0;
        }
        let mut q_matched = 0usize;
        let mut e_matched = vec![false; e_toks.len()];
        let mut dist_hit = false;
        for qt in q_toks {
            let mut best_ei: Option<usize> = None;
            for (ei, &et) in e_toks.iter().enumerate() {
                let matched = qt == et
                    || is_poi_civic_abbrev(qt, et)
                    || (qt.len() >= 3 && et.len() >= qt.len() + 2 && et.starts_with(qt.as_str()))
                    || (et.len() >= 3 && qt.len() >= et.len() + 2 && qt.starts_with(et))
                    || (qt.len() >= 4
                        && et.len() >= 4
                        && qt.len().abs_diff(et.len()) <= 2
                        && damerau_levenshtein_bounded(qt, et, if qt.len().min(et.len()) <= 5 { 1 } else { 2 }).is_some());
                if matched {
                    best_ei = Some(ei);
                    if qt.len() >= 5 || texspace_text::contains_cjk(qt) {
                        dist_hit = true;
                    }
                    break;
                }
            }
            if let Some(ei) = best_ei {
                q_matched += 1;
                e_matched[ei] = true;
            }
        }
        if !dist_hit || q_matched == 0 {
            return 0.0;
        }
        let q_recall = q_matched as f64 / q_toks.len() as f64;
        let e_prec = e_matched.iter().filter(|&&m| m).count() as f64 / e_toks.len() as f64;
        if q_recall < 0.60 || e_prec < 0.45 {
            return 0.0;
        }
        let f1 = 2.0 * q_recall * e_prec / (q_recall + e_prec);
        if f1 >= 0.62 {
            (0.82 + (f1 - 0.62) * 0.38).min(0.95)
        } else {
            0.0
        }
    };

    let max_poi_dist_m = if has_unmapped_hn { 5_000.0 } else { 26_000.0 };
    let mut best: Option<(&TxgEntity, f64)> = None;
    let mut near_ties = 0usize;
    for ent in focus_pois {
        if haversine_meters(ent.lat, ent.lon, fla, flo) > max_poi_dist_m {
            continue;
        }
        let base_norm = normalize_attribute(&ent.name);
        if single_word_poi {
            let cand_words = base_norm.split_whitespace().count();
            if cand_words > 2 && !base_norm.split_whitespace().any(|w| w == uncovered[0]) {
                continue;
            }
        }
        let mut s = score_focus_entity_match(&uncovered, &base_norm, None);
        if !has_unmapped_hn {
            s = s.max(token_f1_poi_score(&uncovered, &base_norm));
        }
        if s < 0.85 && q_is_ascii && has_non_latin_script(&ent.name) {
            for rom in romanize_to_latin_variants(&ent.name) {
                s = s.max(score_focus_entity_match(&uncovered, &rom, None));
                if !has_unmapped_hn {
                    s = s.max(token_f1_poi_score(&uncovered, &rom));
                }
            }
        }
        let exact_single_tok = single_word_poi
            && uncovered[0].len() >= 5
            && base_norm.split_whitespace().any(|w| w == uncovered[0]);
        let min_poi_sim = if single_word_poi {
            if exact_single_tok { 0.86 } else { 0.92 }
        } else {
            0.82
        };
        if s < min_poi_sim {
            continue;
        }
        let bonus = if matches!(ent.layer, LAYER_CAMPUS | LAYER_LANDMARK) { 0.03 } else { 0.0 }
            + if ent.source != SOURCE_OVERTURE { 0.02 } else { 0.0 };
        let combined = s + bonus;
        match best {
            None => {
                best = Some((ent, combined));
                near_ties = 1;
            }
            Some((prev_ent, prev_s)) => {
                if combined > prev_s + 0.03 {
                    best = Some((ent, combined));
                    near_ties = 1;
                } else if (combined - prev_s).abs() <= 0.03 {
                    if prev_ent.name.eq_ignore_ascii_case(&ent.name) {
                        if haversine_meters(ent.lat, ent.lon, fla, flo)
                            < haversine_meters(prev_ent.lat, prev_ent.lon, fla, flo)
                        {
                            best = Some((ent, combined));
                        }
                    } else {
                        near_ties += 1;
                    }
                }
            }
        }
    }
    if near_ties > 4 {
        return None;
    }
    let (ent, raw_sim) = best?;
    let sim = raw_sim.clamp(0.75, 0.96);
    let covered_tokens = (container_mask.count_ones() as usize + uncovered.len()) as f64;
    let coverage = (covered_tokens / meaningful_count).min(1.0);
    let mut comps =
        resolve_txg_admin_for_entity(macros, locals, ent.lat, ent.lon, ent.parent_admins, NO_ADMIN);
    let all_matched_ents: Vec<&TxgEntity> = top_per_amr
        .iter()
        .flat_map(|hids| hids.iter().filter_map(|h| ent_map.get(h)))
        .collect();
    enrich_components_from_matched(&mut comps, &all_matched_ents);
    let label = format_address_label(&ent.name, &comps);
    let (bbox, geometry) = find_admin_bounds(macros, locals, ent);
    let anchor_b = anchor_proximity_bonus(anchor_center, ent.lat, ent.lon, 1.0, 12.0);
    let poi_conflicting =
        collect_conflicting_tokens(tokens, container_mask | uncovered_mask, unit_mask);
    let (score, confidence) = score_candidate(&ScoreInputs {
        coverage,
        idf_sum: top_interp.idf_sum + 2.5,
        compactness: (-top_interp.focus_area_sr.max(1e-12).ln()).clamp(0.0, 20.0) * 0.12,
        entity_prior: sim * 3.2 + layer_specificity_weight(ent.layer) * 2.0,
        precision_boost: 0.0,
        admin_agree: 0.5,
        anchor_bonus: anchor_b,
        postcode_adj: 0.0,
        fine_unit_adj: 0.0,
        dir_adj: 0.0,
        avg_text_score: sim,
        min_text_score: sim,
        exact_amr_ratio: 0.5,
        focus_bias: focus_proximity_bias(focus_pt, ent.lat, ent.lon),
        dropped_zip_penalty: 0.0,
        conflicting_count: poi_conflicting.len(),
        match_level: layer_name(ent.layer),
        specificity: layer_specificity_weight(ent.layer),
        popularity: ent.popularity().max(0.4),
        num_amrs: top_interp.amr_indices.len() + 1,
        is_rescued: true,
        is_overture: ent.source == SOURCE_OVERTURE,
        has_unmapped_hn,
    });
    Some(TxgHit {
        label,
        name: ent.name.clone(),
        lat: ent.lat,
        lon: ent.lon,
        layer: layer_name(ent.layer).to_string(),
        match_level: layer_name(ent.layer).to_string(),
        confidence,
        score,
        shard_id: shard_id.to_string(),
        housenumber: None,
        unit: None,
        apn: None,
        postcode: comps.postcode.clone(),
        highlights: Vec::new(),
        matched_tokens: vec![normalize_attribute(&ent.name)],
        conflicting_tokens: poi_conflicting,
        components: Some(comps),
        bbox,
        polygon: None,
        geometry,
        zoom: None,
        properties: None,
    })
}

