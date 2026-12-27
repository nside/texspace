//! Sans-I/O forward search (`SearchSession`, `step_search`) orchestrating range-fetch stages,
//! candidate emitters (`search_addr`, `search_place`, `search_poi_expand`), and GBDT calibration.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use texspace_spatial::{Footprint, haversine_meters, parse_direct_location};
use texspace_text::query_parse::*;
use texspace_text::{
    compute_web_noise_mask, extract_sub_premise, name_mentions_airport, normalize_attribute,
    tokenize,
};

use super::cache::TxgCache;
use super::fuzzy::{damerau_levenshtein_bounded, is_fuzzy_eligible};
use super::helpers::{
    SOURCE_CANONICAL, first_clause_break, interp_has_narrow_amr,
    is_authoritative_major_macro_match, is_iata_query, is_skipped_broad_admin,
    query_mentions_airport,
};
use super::house::{
    Interp, MatchedAmr, ShardInterpPlan, compute_interp_anchor, postcode_effective_radius_m,
};
use super::admin::backfill_shard_hits;
use super::rank::dedup_ranked_hits;
use super::router::{
    RoutedShardList, RouterQuery, SpanCandidate, build_query_spans, pick_shard_for_point,
    route_query_shards,
};
use super::search_addr::{
    emit_intersection_candidates, emit_rescued_street_candidates, emit_street_address_candidates,
    has_intersection_connector,
};
use super::search_place::{
    apply_txg_intra_shard_grounding_guard, emit_bare_macro_admin_candidates, emit_place_candidates,
};
use super::search_poi_expand::{
    try_txg_address_poi_fallback, try_txg_focus_scoped_poi_expansion,
    try_txg_viewport_local_place_match,
};
use super::search_stages::*;
use super::types::*;
use crate::codec::NO_ADMIN;
use crate::format::*;
use crate::overlay::collect_overlay_search_hits;

type Stage1Routed = (RoutedShardList, Vec<TxgHit>);
type BarePlaceAdmin = (u32, bool, TxgAdmin, Vec<TxgAdmin>);
type BarePlaceMacroPolys = (HashMap<(usize, u32), TxgAdmin>, Vec<Vec<BarePlaceAdmin>>);

/// Shared borrowed per-shard scoring context passed to `search_addr` and `search_place`.
pub(super) struct ShardScoreCtx<'a> {
    pub si: usize,
    pub shard_id: &'a str,
    pub shard_postal_prom: u8,
    pub trimmed: &'a str,
    pub trimmed_low: &'a str,
    pub tokens: &'a [String],
    pub unit_display: Option<&'a str>,
    pub unit_mask: u64,
    pub clause_break_mask: u64,
    pub first_comma_tok: usize,
    pub query_postcodes: &'a [String],
    pub query_zip_mask: u64,
    pub is_intersection_query: bool,
    pub focus_pt: Option<(f64, f64)>,
    pub meaningful_count: f64,
    pub query_mentions_airport: bool,
    pub ent_map: &'a HashMap<u32, TxgEntity>,
    pub amrs: &'a [MatchedAmr],
    pub macros: &'a [TxgAdmin],
    pub locals: &'a [TxgAdmin],
    pub boot_admins: &'a [RouterAdminRow],
    pub addr_by_street: &'a HashMap<(usize, u32), Vec<TxgAddr>>,
    pub focus_pois: &'a [TxgEntity],
    pub poi_tok_df: &'a HashMap<String, usize>,
    pub macro_poly_by_idx: &'a HashMap<(usize, u32), TxgAdmin>,
    pub cross_shard_admin_norms: &'a HashSet<&'a str>,
    pub cross_shard_macro_admin_norms: &'a HashSet<&'a str>,
    pub cross_shard_major_macro_norms: &'a HashSet<&'a str>,
    pub has_cross_shard_major_iata: bool,
    pub has_cross_shard_canonical_iata: bool,
    pub shard_major_city_norms: &'a HashSet<String>,
    pub shard_canonical_airports: &'a [(String, f64, f64)],
    pub shard_city_anchors: &'a [(f64, f64)],
    pub shard_exact_pc_pts: &'a [(f64, f64, f64)],
}

/// Shared borrowed per-interpretation scoring context passed to `search_addr` and `search_place`.
pub(super) struct InterpScoreCtx<'a> {
    pub interp: &'a Interp,
    pub entities_per_amr: &'a [Vec<&'a TxgEntity>],
    pub all_matched_ents: &'a [&'a TxgEntity],
    pub verified_mask: u64,
    pub verified_idf: f64,
    pub verified_amrs_cnt: usize,
    pub matched_toks: &'a [String],
    pub avg_text_score: f64,
    pub min_text_score: f64,
    pub exact_amr_ratio: f64,
    pub non_broad_amrs: usize,
    pub dropped_zip_penalty: f64,
    pub compactness: f64,
    pub unmapped_hns: &'a [(usize, String)],
    pub anchor_center: Option<(f64, f64)>,
    pub fine_unit_center: Option<(f64, f64)>,
    pub anchor_rank: u8,
}

/// Stateful Sans-I/O forward-search session that preserves parsed tokens/spans and completed
/// stage outputs across `Step::NeedRanges` wakeups — eliminating `O(R²)` stage re-execution.
pub struct SearchSession {
    target: TxgTarget,
    query: String,
    trimmed: String,
    opts: TxgQueryOptions,
    limit: usize,
    tokens: Vec<String>,
    unit_display: Option<String>,
    unit_mask: u64,
    clause_break_mask: u64,
    spans: Vec<SpanCandidate>,
    query_postcodes: Vec<String>,
    is_intersection_query: bool,
    direct_hit: Option<TxgHit>,
    stage1: Option<Stage1Routed>,
    stage2: Option<Vec<(String, Arc<ShardRoot>)>>,
    stage3: Option<AttrMacroStage>,
    stage4: Option<Vec<ShardInterpPlan>>,
    stage5: Option<EntityStage>,
}

impl SearchSession {
    fn empty_with(
        target: TxgTarget,
        query: &str,
        trimmed: String,
        opts: TxgQueryOptions,
        limit: usize,
        direct_hit: Option<TxgHit>,
    ) -> Self {
        Self {
            target,
            query: query.to_string(),
            trimmed,
            opts,
            limit,
            tokens: Vec::new(),
            unit_display: None,
            unit_mask: 0,
            clause_break_mask: 0,
            spans: Vec::new(),
            query_postcodes: Vec::new(),
            is_intersection_query: false,
            direct_hit,
            stage1: None,
            stage2: None,
            stage3: None,
            stage4: None,
            stage5: None,
        }
    }

    pub fn new(target: TxgTarget, query: &str, opts: TxgQueryOptions) -> Self {
        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let trimmed = query.trim().to_string();
        if trimmed.is_empty() {
            return Self::empty_with(target, query, trimmed, opts, limit, None);
        }
        if let Some(loc) = parse_direct_location(&trimmed) {
            let hit = TxgHit::from_direct_location(loc, &trimmed);
            return Self::empty_with(target, query, trimmed, opts, limit, Some(hit));
        }
        let tokens = tokenize(&trimmed);
        let sub_premise = extract_sub_premise(&trimmed, &tokens);
        let unit_display = sub_premise.as_ref().map(|u| u.display.clone());
        let unit_mask =
            expand_unit_mask(&tokens, sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0))
                | compute_web_noise_mask(&trimmed, &tokens);
        let paren_mask = compute_mid_paren_mask(&trimmed, &tokens);
        let clause_break_mask = compute_clause_break_mask(&trimmed, &tokens);
        let spans = build_query_spans(&tokens, unit_mask, paren_mask, clause_break_mask);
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
            clause_break_mask,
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
            let target_shards: RoutedShardList = match &self.target {
                TxgTarget::SingleShard { shard_path } => {
                    vec![(shard_path.clone(), None, Vec::new(), 0)]
                }
                TxgTarget::Routed { router_path } => {
                    let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                        return Ok(Step::NeedRanges(missing));
                    };
                    let Some(routed) = route_query_shards(
                        &RouterQuery {
                            router_path,
                            router: &router,
                            tokens: &self.tokens,
                            spans: &self.spans,
                            clause_break_mask: self.clause_break_mask,
                            focus_pt,
                        },
                        cache,
                        &mut missing,
                    )?
                    else {
                        if let Some((fla, flo)) = focus_pt {
                            if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                                if cache.is_shard_available(&sd.rel_path) {
                                    let _ = cache.ensure_shard(
                                        &sd.rel_path,
                                        Some(sd.shard_root_end),
                                        &mut missing,
                                    );
                                }
                            }
                        }
                        return Ok(Step::NeedRanges(missing));
                    };
                    routed
                        .into_iter()
                        .filter(|(sp, _, _, _)| cache.is_shard_available(sp))
                        .collect()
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
            let mut roots = Vec::with_capacity(target_shards.len());
            for (sp, hint, _, _) in target_shards {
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

        // Stage 3: Load candidate ATTR blocks + ADMIN_NAMES / ADMIN_MACRO across selected shards.
        if self.stage3.is_none() {
            let stage3 = stage_load_attrs_and_macros(
                roots,
                &self.tokens,
                self.clause_break_mask,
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
        let qctx = SearchQueryCtx {
            query: &self.query,
            trimmed: &self.trimmed,
            tokens: &self.tokens,
            unit_display: self.unit_display.as_deref(),
            unit_mask: self.unit_mask,
            clause_break_mask: self.clause_break_mask,
            query_postcodes: &self.query_postcodes,
            global_query_zip_mask,
            is_intersection_query: self.is_intersection_query,
            focus_pt,
            limit: self.limit,
        };

        // Stage 4: TEXSPACE S2 CellUnion DFS + posting entity ID materialization.
        if self.stage4.is_none() {
            let shard_admin_hints: Vec<Vec<(f64, f64)>> = self
                .stage1
                .as_ref()
                .map(|(ts, _)| ts.iter().map(|(_, _, h, _)| h.clone()).collect())
                .unwrap_or_default();
            let plans = stage_plan_interps(
                &qctx,
                roots,
                &attr_stage.shard_attr_hits,
                &attr_stage.shard_macros,
                &shard_admin_hints,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage4 = Some(plans);
        }
        let shard_plans = self.stage4.as_ref().unwrap();

        // Stage 5: Load ENTS Hilbert blocks + speculative ADDR/local-ADMIN prefetch.
        if self.stage5.is_none() {
            let ent_stage = stage_load_entities(
                &qctx,
                roots,
                shard_plans,
                &attr_stage.shard_attr_hits,
                cache,
                &mut missing,
            )?;
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            self.stage5 = Some(ent_stage);
        }
        let ent_stage = self.stage5.as_ref().unwrap();

        // Stage 6: Load ADDR + local ADMIN + lazy TXS4 `MACRO_POLY` blocks in 1 parallel RTT.
        let addr_stage = stage_load_addrs_and_locals(
            &qctx,
            roots,
            shard_plans,
            attr_stage,
            ent_stage,
            cache,
            &mut missing,
        )?;
        let (macro_poly_by_idx, bare_place_admins) = load_search_macro_polys(
            &qctx,
            roots,
            shard_plans,
            attr_stage,
            ent_stage,
            &addr_stage,
            cache,
            &mut missing,
        )?;
        if !missing.is_empty() {
            return Ok(Step::NeedRanges(missing));
        }

        let (shard_postal_proms, overlay_hits) = {
            let st1 = self.stage1.as_ref().unwrap();
            (
                st1.0.iter().map(|(_, _, _, pp)| *pp).collect::<Vec<u8>>(),
                st1.1.clone(),
            )
        };
        score_and_finalize_search(
            &qctx,
            SearchLoadedStages {
                roots,
                shard_postal_proms: &shard_postal_proms,
                shard_plans,
                attr_stage,
                ent_stage,
                addr_stage,
                macro_poly_by_idx: &macro_poly_by_idx,
                bare_place_admins: &bare_place_admins,
                overlay_hits,
            },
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

/// Load a matched locality's boundary only when it could replace a different
/// pack-time locality. The street and its rooftops may straddle a municipal boundary.
fn contested_localities(
    si: usize,
    plan: &ShardInterpPlan,
    entities: &HashMap<u32, TxgEntity>,
    addresses: &HashMap<(usize, u32), Vec<TxgAddr>>,
    macros: &[TxgAdmin],
    index: &super::cache::MacroAdminIndex,
    root: &ShardRoot,
) -> Vec<u32> {
    let mut wanted = Vec::new();
    for (_, groups) in &plan.interp_entities {
        let matched = || groups.iter().flatten().filter_map(|id| entities.get(id));
        let mut localities = matched().filter(|e| e.layer == LAYER_LOCALITY).peekable();
        if localities.peek().is_none() {
            continue;
        }
        let mut parents = HashSet::new();
        for e in matched().filter(|e| e.layer == LAYER_STREET || is_poi_layer(e.layer)) {
            parents.insert(e.parent_admins[3]);
            if let Some(rows) = addresses.get(&(si, e.hilbert_id)) {
                parents.extend(rows.iter().map(|a| a.locality_override));
            }
        }
        parents.remove(&NO_ADMIN);
        if parents.is_empty() {
            continue;
        }
        for locality in localities {
            let name = normalize_attribute(&locality.name);
            if !parents.iter().any(|&idx| {
                macros.get(idx as usize).is_some_and(|m| {
                    m.name != locality.name && normalize_attribute(&m.name) != name
                })
            }) {
                continue;
            }
            // A locality's centroid may itself belong to a different municipality.
            // Match its own ADMIN_NAMES row and prune distant namesakes by block bounds.
            for &i in index.exact.get(&name).into_iter().flatten() {
                let adm = &macros[i];
                if adm.layer == LAYER_LOCALITY
                    && adm.name == locality.name
                    && adm.pop_q8 == locality.pop_q8
                    && root.find_macro_poly_by_idx(i as u32).is_some_and(|f| {
                        (f.min_lat..=f.max_lat).contains(&locality.lat)
                            && (f.min_lon..=f.max_lon).contains(&locality.lon)
                    })
                    && !wanted.contains(&(i as u32))
                {
                    wanted.push(i as u32);
                }
            }
        }
    }
    wanted
}

/// Lazy TXS4 `MACRO_POLY` reads share Stage 6 with ADDR and local ADMIN.
fn load_search_macro_polys(
    qctx: &SearchQueryCtx<'_>,
    roots: &[(String, Arc<ShardRoot>)],
    shard_plans: &[ShardInterpPlan],
    attr_stage: &AttrMacroStage,
    ent_stage: &EntityStage,
    addr_stage: &AddrAndLocalStage,
    cache: &mut TxgCache,
    missing: &mut Vec<RangeReq>,
) -> Result<BarePlaceMacroPolys> {
    let (trimmed, tokens, unit_mask) = (qctx.trimmed, qctx.tokens, qctx.unit_mask);
    let mut macro_poly_by_idx: HashMap<(usize, u32), TxgAdmin> = HashMap::new();
    let mut bare_place_admins: Vec<Vec<BarePlaceAdmin>> = vec![Vec::new(); roots.len()];

    let q_norm = normalize_attribute(trimmed);
    let bare_place = tokens.len() <= 4
        && extract_unmapped_house_numbers(tokens, unit_mask).is_empty()
        && !attr_has_street_suffix(&q_norm)
        && !query_mentions_airport(tokens)
        && q_norm.len() >= 3;

    let mut per_shard_matches: Vec<Vec<(u32, bool)>> = vec![Vec::new(); roots.len()];
    for (si, (sp, root)) in roots.iter().enumerate() {
        let macros = &attr_stage.shard_macros[si];
        let macro_idx = cache.get_or_build_macro_index(macros);
        let mut want_idxs = contested_localities(
            si,
            &shard_plans[si],
            &ent_stage.shard_entities[si],
            &addr_stage.addr_by_street,
            macros,
            &macro_idx,
            root,
        );
        let mut matched_admins: Vec<(usize, bool)> = Vec::new();
        if bare_place {
            if let Some(exact_idxs) = macro_idx.exact.get(&q_norm) {
                matched_admins.extend(exact_idxs.iter().map(|&ai| (ai, true)));
            }
            for &exp in expand_metro_and_territory_code(&q_norm) {
                if let Some(exact_idxs) = macro_idx.exact.get(exp) {
                    matched_admins.extend(exact_idxs.iter().map(|&ai| (ai, true)));
                }
            }
            if q_norm == "nyc" {
                if let Some(exact_idxs) = macro_idx.exact.get("new york") {
                    matched_admins.extend(
                        exact_idxs
                            .iter()
                            .copied()
                            .filter(|&ai| macros[ai].layer == LAYER_LOCALITY)
                            .map(|ai| (ai, true)),
                    );
                }
            } else if matches!(q_norm.as_str(), "dc" | "was") {
                if let Some(exact_idxs) = macro_idx.exact.get("washington") {
                    matched_admins.extend(
                        exact_idxs
                            .iter()
                            .copied()
                            .filter(|&ai| macros[ai].layer == LAYER_LOCALITY)
                            .map(|ai| (ai, true)),
                    );
                }
            }
            if is_fuzzy_eligible(&q_norm) && !is_iata_query(tokens) {
                for (ai, admin_norm) in &macro_idx.high_pop {
                    if admin_norm != &q_norm
                        && damerau_levenshtein_bounded(&q_norm, admin_norm, 1) == Some(1)
                    {
                        matched_admins.push((*ai, false));
                    }
                }
            }
            matched_admins.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| macros[b.0].pop_q8.cmp(&macros[a.0].pop_q8))
                    .then_with(|| macros[a.0].layer.cmp(&macros[b.0].layer))
            });
            matched_admins.truncate(32);

            want_idxs.extend(matched_admins.iter().map(|&(ai, _)| ai as u32));
            for (_, per_amr) in shard_plans[si].interp_entities.iter().take(4) {
                for hids in per_amr {
                    for hid in hids.iter().take(8) {
                        if let Some(e) = ent_stage.shard_entities[si].get(hid) {
                            if (e.layer as usize) < 4 {
                                let pidx = e.parent_admins[e.layer as usize];
                                if pidx != NO_ADMIN && !want_idxs.contains(&pidx) {
                                    want_idxs.push(pidx);
                                }
                                let enorm = normalize_attribute(&e.name);
                                if let Some(exact_idxs) = macro_idx.exact.get(&enorm) {
                                    for &ai in exact_idxs.iter().take(4) {
                                        if macros[ai].layer == e.layer
                                            && !want_idxs.contains(&(ai as u32))
                                        {
                                            want_idxs.push(ai as u32);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut seen_mp_offs: HashSet<u64> = HashSet::new();
        for ai in want_idxs {
            if let Some(mp) = root.find_macro_poly_by_idx(ai) {
                if seen_mp_offs.insert(mp.block.offset) {
                    if let Some(rows) =
                        cache.get_shard_admin_block(sp, root.compression, mp.block, missing)?
                    {
                        for (off, row) in rows.iter().enumerate() {
                            macro_poly_by_idx
                                .insert((si, mp.first_admin_idx + off as u32), row.clone());
                        }
                    }
                }
            }
        }
        per_shard_matches[si] = matched_admins
            .into_iter()
            .map(|(ai, ex)| (ai as u32, ex))
            .collect();
    }
    if !missing.is_empty() {
        return Ok((macro_poly_by_idx, bare_place_admins));
    }

    for (si, (sp, root)) in roots.iter().enumerate() {
        let ent_map = &ent_stage.shard_entities[si];
        for &(ai, exact_admin) in &per_shard_matches[si] {
            let Some(admin) = macro_poly_by_idx.get(&(si, ai)).cloned() else {
                continue;
            };
            let mut enclosing: Vec<TxgAdmin> = Vec::new();
            let has_ent_parents = ent_map.values().any(|e| {
                e.layer == admin.layer
                    && e.name.eq_ignore_ascii_case(&admin.name)
                    && haversine_meters(e.lat, e.lon, admin.lat, admin.lon) <= 50_000.0
            });
            if admin.layer >= LAYER_REGION && !has_ent_parents {
                for mp in root.find_macro_polys_for_point(admin.lat, admin.lon, 64) {
                    if let Some(rows) =
                        cache.get_shard_admin_block(sp, root.compression, mp.block, missing)?
                    {
                        enclosing.extend(rows.iter().cloned());
                    }
                }
            }
            bare_place_admins[si].push((ai, exact_admin, admin, enclosing));
        }
    }
    Ok((macro_poly_by_idx, bare_place_admins))
}

struct SearchLoadedStages<'a> {
    roots: &'a [(String, Arc<ShardRoot>)],
    shard_postal_proms: &'a [u8],
    shard_plans: &'a [ShardInterpPlan],
    attr_stage: &'a AttrMacroStage,
    ent_stage: &'a EntityStage,
    addr_stage: AddrAndLocalStage,
    macro_poly_by_idx: &'a HashMap<(usize, u32), TxgAdmin>,
    bare_place_admins: &'a [Vec<BarePlaceAdmin>],
    overlay_hits: Vec<TxgHit>,
}

fn score_and_finalize_search(
    qctx: &SearchQueryCtx<'_>,
    stages: SearchLoadedStages<'_>,
    cache: &mut TxgCache,
) -> Result<Step<TxgSearchResponse>> {
    let SearchQueryCtx {
        query,
        trimmed,
        tokens,
        unit_display,
        unit_mask,
        clause_break_mask,
        query_postcodes,
        global_query_zip_mask,
        is_intersection_query,
        focus_pt,
        limit,
    } = *qctx;
    let SearchLoadedStages {
        roots,
        shard_postal_proms,
        shard_plans,
        attr_stage,
        ent_stage,
        addr_stage,
        macro_poly_by_idx,
        bare_place_admins,
        overlay_hits,
    } = stages;
    let cached_router = cache.any_cached_router();
    let router_shards: Option<&[ShardCatalogEntry]> =
        cached_router.as_deref().map(|r| r.shards.as_slice());
    let boot_admins: &[RouterAdminRow] = cached_router
        .as_deref()
        .map(|r| r.top_admins.as_slice())
        .unwrap_or(&[]);
    let AddrAndLocalStage {
        addr_by_street,
        admin_locals_by_shard,
        rescued_streets_by_shard,
    } = addr_stage;

    let meaningful_count = count_meaningful_tokens(tokens, unit_mask).max(1) as f64;
    let trimmed_low = trimmed.to_ascii_lowercase();
    let first_comma_tok = first_clause_break(clause_break_mask);
    let q_norm = normalize_attribute(trimmed);
    let q_mentions_airport = query_mentions_airport(tokens);
    let q_is_iata = is_iata_query(tokens);
    let iata_airport_norm = q_is_iata.then(|| format!("{} airport", tokens[0]));
    let mut candidates: Vec<TxgHit> = Vec::new();

    // Cross-shard prominent admin norms prevent a suffix-less road, Overture venue, or namesake
    // landmark in Shard B from beating a prominent city/region/country in Shard A.
    let mut cross_shard_admin_norms: HashSet<&str> = HashSet::new();
    let mut cross_shard_macro_admin_norms: HashSet<&str> = HashSet::new();
    let mut cross_shard_major_macro_norms: HashSet<&str> = HashSet::new();
    let mut has_cross_shard_major_iata = false;
    // Data-driven country & broad-country detection (zero hardcoded country names):
    // Maps every exact `LAYER_COUNTRY` AMR norm present in a routed shard to its canonical country
    // name(s) and whether it is a non-city-state country. Non-city-state countries are excluded
    // from 10/15/35/100 km local-grounding anchors while ALL matched country AMRs still ground
    // exact country-contradiction checks even when no bare `country` hit is emitted.
    let mut known_country_attrs: HashMap<String, (bool, Vec<String>)> = HashMap::new();
    let mut city_state_norms: HashSet<String> = HashSet::new();
    let mut record_country = |attr_norm: &str, canonical_name: &str, is_broad: bool| {
        let cn = normalize_attribute(canonical_name);
        if cn.is_empty() {
            return;
        }
        let entry = known_country_attrs
            .entry(attr_norm.to_string())
            .or_insert_with(|| (false, Vec::new()));
        entry.0 |= is_broad;
        if !entry.1.contains(&cn) {
            entry.1.push(cn);
        }
    };
    let boot_country_stats = |norm: &str, cur_shard_id: &str| -> (usize, bool, Vec<String>) {
        let Some(router) = cached_router.as_deref() else {
            return (0, false, Vec::new());
        };
        let rows = router.find_boot_admins(norm);
        let mut country_shards = 0usize;
        let mut has_boot_locality = false;
        let mut cur_shard_names: Vec<String> = Vec::new();
        for r in rows {
            if r.layer == LAYER_COUNTRY {
                country_shards += 1;
                if router
                    .shards
                    .get(r.shard_idx as usize)
                    .is_some_and(|s| s.shard_id == cur_shard_id)
                    && !cur_shard_names.contains(&r.display_name)
                {
                    cur_shard_names.push(r.display_name.clone());
                }
            } else if r.layer == LAYER_LOCALITY && r.pop_q8 >= 166 {
                has_boot_locality = true;
            }
        }
        (country_shards, has_boot_locality, cur_shard_names)
    };
    for (si, plan) in shard_plans.iter().enumerate() {
        let shard_id = roots[si].1.shard_id.as_str();
        let ent_map = &ent_stage.shard_entities[si];
        let amrs = &attr_stage.shard_attr_hits[si];
        let macros = &attr_stage.shard_macros[si];
        for amr in amrs {
            if !amr.exact || attr_has_street_suffix(&amr.row.norm) {
                continue;
            }
            let (boot_country_shards, has_boot_locality, cur_shard_boot_countries) =
                boot_country_stats(&amr.row.norm, shard_id);
            let is_large_country =
                boot_country_shards >= 2 || amr.row.footprint.area_steradians() > 5.0e-4;
            let is_city_state = !is_large_country
                && (has_boot_locality
                    || macros.iter().any(|m| {
                        m.layer == LAYER_LOCALITY
                            && m.popularity() >= 0.65
                            && normalize_attribute(&m.name) == amr.row.norm
                    }));
            if is_city_state {
                city_state_norms.insert(amr.row.norm.clone());
            }
            let is_broad = !is_city_state;
            for m in macros.iter() {
                if m.layer == LAYER_COUNTRY && normalize_attribute(&m.name) == amr.row.norm {
                    record_country(&amr.row.norm, &m.name, is_broad);
                }
            }
            for cname in &cur_shard_boot_countries {
                record_country(&amr.row.norm, cname, is_broad);
            }
        }
        for (interp, per_amr_hids) in &plan.interp_entities {
            for (&ai, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[ai];
                if !amr.exact || attr_has_street_suffix(&amr.row.norm) {
                    continue;
                }
                let (boot_country_shards, _, _) = boot_country_stats(&amr.row.norm, shard_id);
                let is_large_country =
                    boot_country_shards >= 2 || amr.row.footprint.area_steradians() > 5.0e-4;
                let is_city_state = !is_large_country
                    && (city_state_norms.contains(&amr.row.norm)
                        || hids.iter().filter_map(|id| ent_map.get(id)).any(|e| {
                            e.layer == LAYER_LOCALITY
                                && e.popularity() >= 0.65
                                && normalize_attribute(&e.name) == amr.row.norm
                        }));
                if is_city_state {
                    city_state_norms.insert(amr.row.norm.clone());
                }
                let is_broad = !is_city_state;
                for e in hids.iter().filter_map(|id| ent_map.get(id)) {
                    if e.layer == LAYER_COUNTRY {
                        record_country(&amr.row.norm, &e.name, is_broad);
                    }
                    let pop = e.popularity();
                    if is_admin_or_subadmin_layer(e.layer) && pop >= 0.45 {
                        cross_shard_admin_norms.insert(amr.row.norm.as_str());
                    }
                    if is_macro_admin_layer(e.layer) && pop >= 0.55 {
                        cross_shard_macro_admin_norms.insert(amr.row.norm.as_str());
                        if amr.len == tokens.len() {
                            cross_shard_macro_admin_norms.insert(q_norm.as_str());
                        }
                    }
                    if is_authoritative_major_macro_match(e, &amr.row.norm, &q_norm) {
                        cross_shard_major_macro_norms.insert(amr.row.norm.as_str());
                        if amr.len == tokens.len() {
                            cross_shard_major_macro_norms.insert(q_norm.as_str());
                        }
                    }
                    if q_is_iata
                        && e.source == SOURCE_CANONICAL
                        && e.layer == LAYER_CAMPUS
                        && pop >= 0.78
                        && name_mentions_airport(&e.name)
                        && (amr.row.norm == tokens[0]
                            || iata_airport_norm
                                .as_deref()
                                .is_some_and(|an| amr.row.norm == an))
                        && (q_mentions_airport
                            || expand_metro_and_territory_code(&q_norm).is_empty())
                    {
                        has_cross_shard_major_iata = true;
                    }
                }
            }
        }
    }
    let code_is_major_macro = cross_shard_major_macro_norms.contains(q_norm.as_str())
        || !expand_metro_and_territory_code(&q_norm).is_empty();
    let has_cross_shard_canonical_iata =
        q_is_iata && (q_mentions_airport || !code_is_major_macro || has_cross_shard_major_iata);
    for norm in &city_state_norms {
        if let Some(entry) = known_country_attrs.get_mut(norm) {
            entry.0 = false;
        }
    }

    for (si, plan) in shard_plans.iter().enumerate() {
        let (_, root) = &roots[si];
        let ent_map = &ent_stage.shard_entities[si];
        let amrs = &attr_stage.shard_attr_hits[si];
        let macros = &attr_stage.shard_macros[si];
        let locals = &admin_locals_by_shard[si];

        let mut shard_major_city_norms: HashSet<String> = HashSet::new();
        let mut shard_canonical_airports: Vec<(String, f64, f64)> = Vec::new();
        let mut shard_city_anchors: Vec<(f64, f64)> = Vec::new();
        for e in ent_map.values() {
            if e.layer == LAYER_LOCALITY && e.popularity() >= 0.75 {
                shard_major_city_norms.insert(normalize_attribute(&e.name));
            }
            if matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD) && e.popularity() >= 0.60 {
                shard_city_anchors.push((e.lat, e.lon));
            }
            if (q_mentions_airport || q_is_iata)
                && e.source == SOURCE_CANONICAL
                && e.layer == LAYER_CAMPUS
                && name_mentions_airport(&e.name)
            {
                shard_canonical_airports.push((normalize_attribute(&e.name), e.lat, e.lon));
            }
        }
        for tok in tokens {
            if texspace_text::metro_code_component_names(tok)
                .iter()
                .any(|exp| shard_major_city_norms.contains(*exp))
            {
                shard_major_city_norms.insert(tok.clone());
                for &exp in expand_metro_and_territory_code(tok) {
                    shard_major_city_norms.insert(exp.to_string());
                }
            }
        }

        // Recover leading 4–5 digit postcodes (`"1010 Wien 3 ..."`, `"75001 Paris 12 ..."`) when
        // another numeric token is present and the shard verified an exact `LAYER_POSTALCODE` AMR.
        let mut shard_query_postcodes: Vec<String> = query_postcodes.to_vec();
        let mut shard_zip_mask = global_query_zip_mask;
        if shard_query_postcodes.is_empty() {
            let num_tok_cnt = tokens
                .iter()
                .enumerate()
                .filter(|&(i, t)| {
                    (i >= 64 || (unit_mask & (1u64 << i)) == 0)
                        && !t.is_empty()
                        && t.bytes().all(|b| b.is_ascii_digit())
                })
                .count();
            if num_tok_cnt >= 2 {
                for (it, per_hids) in &plan.interp_entities {
                    for (&ai, hids) in it.amr_indices.iter().zip(per_hids.iter()) {
                        let amr = &amrs[ai];
                        if amr.start == 0
                            && amr.len == 1
                            && amr.exact
                            && (4..=5).contains(&amr.row.norm.len())
                            && amr.row.norm.bytes().all(|b| b.is_ascii_digit())
                            && hids.iter().any(|hid| {
                                ent_map
                                    .get(hid)
                                    .is_some_and(|e| e.layer == LAYER_POSTALCODE)
                            })
                        {
                            if !shard_query_postcodes.contains(&amr.row.norm) {
                                shard_query_postcodes.push(amr.row.norm.clone());
                            }
                            shard_zip_mask |= amr.mask;
                        }
                    }
                }
            }
        }

        let mut shard_exact_pc_pts: Vec<(f64, f64, f64)> = Vec::new();
        if shard_zip_mask != 0 && !shard_query_postcodes.is_empty() {
            let mut seen_pc_hids: HashSet<u32> = HashSet::new();
            for (it, per_hids) in &plan.interp_entities {
                for (&ai, hids) in it.amr_indices.iter().zip(per_hids.iter()) {
                    let amr = &amrs[ai];
                    if (amr.mask & shard_zip_mask) == 0 {
                        continue;
                    }
                    let pc_area_sr = amr.row.footprint.area_steradians();
                    for hid in hids {
                        if let Some(e) = ent_map.get(hid) {
                            if e.layer == LAYER_POSTALCODE
                                && postcode_concordance(&e.name, &shard_query_postcodes)
                                    == PostcodeConcordance::Exact
                                && seen_pc_hids.insert(e.hilbert_id)
                            {
                                let rad_m = postcode_effective_radius_m(pc_area_sr, e.popularity());
                                shard_exact_pc_pts.push((e.lat, e.lon, rad_m));
                            }
                        }
                    }
                }
            }
        }

        let sctx = ShardScoreCtx {
            si,
            shard_id: &root.shard_id,
            shard_postal_prom: shard_postal_proms.get(si).copied().unwrap_or(0),
            trimmed,
            trimmed_low: &trimmed_low,
            tokens,
            unit_display,
            unit_mask,
            clause_break_mask,
            first_comma_tok,
            query_postcodes: &shard_query_postcodes,
            query_zip_mask: shard_zip_mask,
            is_intersection_query,
            focus_pt,
            meaningful_count,
            query_mentions_airport: q_mentions_airport,
            ent_map,
            amrs,
            macros,
            locals,
            boot_admins,
            addr_by_street: &addr_by_street,
            focus_pois: &ent_stage.shard_focus_pois[si],
            poi_tok_df: &ent_stage.shard_poi_tok_df[si],
            macro_poly_by_idx,
            cross_shard_admin_norms: &cross_shard_admin_norms,
            cross_shard_macro_admin_norms: &cross_shard_macro_admin_norms,
            cross_shard_major_macro_norms: &cross_shard_major_macro_norms,
            has_cross_shard_major_iata,
            has_cross_shard_canonical_iata,
            shard_major_city_norms: &shard_major_city_norms,
            shard_canonical_airports: &shard_canonical_airports,
            shard_city_anchors: &shard_city_anchors,
            shard_exact_pc_pts: &shard_exact_pc_pts,
        };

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

            let has_narrow_amr = interp_has_narrow_amr(interp, amrs);
            let mut verified_mask = 0u64;
            let mut verified_idf = 0.0f64;
            let mut verified_amrs_cnt = 0usize;
            let mut matched_toks: Vec<String> = Vec::with_capacity(interp.amr_indices.len());
            let mut text_score_sum = 0.0f64;
            let mut min_text_score = 1.0_f64;
            let mut exact_cnt = 0usize;
            for (&ai, grp) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                let amr = &amrs[ai];
                if grp.is_empty() && !is_skipped_broad_admin(&amr.row, has_narrow_amr) {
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

            let unmapped_hns = extract_unmapped_house_numbers(tokens, verified_mask | unit_mask);
            let (anchor_center, fine_unit_center, anchor_rank) = compute_interp_anchor(
                interp,
                per_amr_hids,
                amrs,
                ent_map,
                !unmapped_hns.is_empty(),
            );
            let non_broad_amrs = entities_per_amr
                .iter()
                .filter(|g| {
                    g.iter()
                        .any(|e| !matches!(e.layer, LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY))
                })
                .count();
            let base_cov_ratio = (verified_mask.count_ones() as f64) / meaningful_count;
            let dropped_zip_penalty = if global_query_zip_mask != 0
                && (verified_mask & global_query_zip_mask) == 0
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

            let ictx = InterpScoreCtx {
                interp,
                entities_per_amr: &entities_per_amr,
                all_matched_ents: &all_matched_ents,
                verified_mask,
                verified_idf,
                verified_amrs_cnt,
                matched_toks: &matched_toks,
                avg_text_score: text_score_sum / (verified_amrs_cnt as f64),
                min_text_score,
                exact_amr_ratio: (exact_cnt as f64) / (verified_amrs_cnt as f64),
                non_broad_amrs,
                dropped_zip_penalty,
                compactness,
                unmapped_hns: &unmapped_hns,
                anchor_center,
                fine_unit_center,
                anchor_rank,
            };

            let mut emitted_address = false;
            if unmapped_hns.is_empty() && is_intersection_query {
                emitted_address |= emit_intersection_candidates(&sctx, &ictx, &mut candidates);
            }
            let addr_start = candidates.len();
            if !unmapped_hns.is_empty() {
                emitted_address |= emit_street_address_candidates(&sctx, &ictx, &mut candidates);
            }
            let only_conflicting_addr = emitted_address
                && candidates[addr_start..].iter().all(|c| !c.conflicting_tokens.is_empty())
                && ictx
                    .all_matched_ents
                    .iter()
                    .any(|e| matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS));
            if !emitted_address || only_conflicting_addr {
                emit_place_candidates(&sctx, &ictx, &mut candidates);
            }
        }

        // 2b. Standalone bare macro-admin fallback/elevation.
        if !(q_is_iata && has_cross_shard_canonical_iata) {
            emit_bare_macro_admin_candidates(&sctx, &bare_place_admins[si], &mut candidates);
        }

        // 3. Locally rescued fuzzy street hits.
        emit_rescued_street_candidates(&sctx, &rescued_streets_by_shard[si], &mut candidates);

        // 4-5. Focus-scoped POI expansion, address POI fallback, and viewport local place match.
        emit_focus_poi_and_viewport_candidates(
            &sctx,
            plan,
            rescued_streets_by_shard[si].is_empty(),
            &mut candidates,
        );
    }

    candidates.extend(overlay_hits);
    apply_txg_intra_shard_grounding_guard(&mut candidates, &known_country_attrs);
    let mut results = dedup_ranked_hits(candidates, limit);

    for (si, (_, root)) in roots.iter().enumerate() {
        backfill_shard_hits(
            &mut results,
            &root.shard_id,
            &attr_stage.shard_macros[si],
            ent_stage.shard_entities[si].values(),
            router_shards,
            cache,
        );
    }

    Ok(Step::Done(TxgSearchResponse {
        query: query.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

fn emit_focus_poi_and_viewport_candidates(
    sctx: &ShardScoreCtx<'_>,
    plan: &ShardInterpPlan,
    no_rescued_streets: bool,
    candidates: &mut Vec<TxgHit>,
) {
    let has_exact_addr_in_shard = candidates.iter().any(|c| {
        c.shard_id == sctx.shard_id
            && c.conflicting_tokens.is_empty()
            && matches!(c.match_level.as_str(), "rooftop" | "parcel")
    });
    let has_exact_canonical_poi_in_shard = candidates.iter().any(|c| {
        c.shard_id == sctx.shard_id
            && c.confidence >= 0.95
            && c.conflicting_tokens.is_empty()
            && (c.layer == "campus"
                || (!sctx.query_mentions_airport && c.layer == "landmark")
                || (!sctx.query_mentions_airport
                    && c.layer == "venue"
                    && c.matched_tokens.len() >= 3
                    && plan.focus_expansion_center.is_none_or(|(cla, clo)| {
                        haversine_meters(cla, clo, c.lat, c.lon) <= 2_500.0
                    })))
    });
    let has_partial_canonical_poi_c1 = !has_exact_canonical_poi_in_shard
        && candidates.iter().any(|c| {
            c.shard_id == sctx.shard_id
                && c.confidence >= 0.95
                && c.conflicting_tokens.len() == 1
                && matches!(c.layer.as_str(), "landmark" | "campus")
        });
    let shard_closest_poi_dist_m: Option<f64> =
        plan.focus_expansion_center.and_then(|(cla, clo)| {
            candidates
                .iter()
                .filter(|c| {
                    c.shard_id == sctx.shard_id
                        && matches!(c.layer.as_str(), "landmark" | "campus" | "venue")
                })
                .map(|c| haversine_meters(cla, clo, c.lat, c.lon))
                .reduce(f64::min)
        });
    let has_exact_intersection_in_shard = candidates
        .iter()
        .any(|c| c.shard_id == sctx.shard_id && c.layer == "intersection");

    let mut emitted_poi_expansion = false;
    if !has_exact_addr_in_shard
        && !has_exact_canonical_poi_in_shard
        && !has_exact_intersection_in_shard
        && no_rescued_streets
        && !sctx.focus_pois.is_empty()
    {
        if let Some(hit) = try_txg_focus_scoped_poi_expansion(
            sctx,
            plan,
            has_partial_canonical_poi_c1,
            shard_closest_poi_dist_m,
        ) {
            candidates.push(hit);
            emitted_poi_expansion = true;
        }
    }

    if !emitted_poi_expansion
        && plan.focus_expansion_is_address
        && !has_exact_addr_in_shard
        && !has_exact_canonical_poi_in_shard
        && !has_exact_intersection_in_shard
        && !sctx.focus_pois.is_empty()
    {
        let best_addr_or_street_score = candidates
            .iter()
            .filter(|c| {
                c.shard_id == sctx.shard_id
                    && matches!(c.layer.as_str(), "address" | "parcel" | "street")
            })
            .map(|c| c.score)
            .fold(f64::NEG_INFINITY, f64::max);
        let best_coarse_score = candidates
            .iter()
            .filter(|c| {
                c.shard_id == sctx.shard_id
                    && matches!(
                        c.layer.as_str(),
                        "postalcode" | "locality" | "macrohood" | "neighbourhood"
                    )
            })
            .map(|c| c.score)
            .fold(f64::NEG_INFINITY, f64::max);
        if best_coarse_score.is_finite() && best_coarse_score > best_addr_or_street_score {
            if let Some(hit) = try_txg_address_poi_fallback(sctx, plan, best_coarse_score) {
                candidates.push(hit);
            }
        }
    }

    if let Some((fla, flo)) = sctx.focus_pt {
        let best_cand_score = candidates
            .iter()
            .map(|c| c.score)
            .fold(f64::NEG_INFINITY, f64::max);
        let has_close_cand = candidates.iter().any(|c| {
            haversine_meters(fla, flo, c.lat, c.lon) <= 5_000.0
                && c.score >= best_cand_score - 0.25
        });
        let has_digit = sctx
            .tokens
            .iter()
            .any(|t| t.bytes().any(|b| b.is_ascii_digit()));
        if !has_close_cand
            && !has_exact_addr_in_shard
            && sctx.tokens.len() <= 3
            && !has_digit
            && !attr_has_street_suffix(&normalize_attribute(sctx.trimmed))
        {
            if let Some(hit) = try_txg_viewport_local_place_match(sctx, (fla, flo)) {
                candidates.push(hit);
            }
        }
    }
}
