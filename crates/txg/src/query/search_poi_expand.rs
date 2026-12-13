//! Focus-scoped POI expansion, viewport local place matching, and co-located POI snapping/fallback.

use std::collections::HashMap;

use texspace_spatial::{geometry_to_compact_geojson, haversine_meters};
use texspace_text::query_parse::*;
use texspace_text::{
    is_bare_street_affix, is_numeric_like, is_stopword, normalize_attribute,
    romanize_to_latin_variants, score_focus_entity_match,
};

use super::admin::*;
use super::fuzzy::damerau_levenshtein_bounded;
use super::helpers::{
    SOURCE_CANONICAL, first_clause_break, is_commercial_or_overture_poi, is_generic_poi_descriptor,
    is_skipped_broad_admin, query_mentions_airport,
};
use super::house::{Interp, ShardInterpPlan, compute_interp_anchor};
use super::rank::*;
use super::search::ShardScoreCtx;
use super::types::*;
use crate::codec::NO_ADMIN;
use crate::format::*;

struct PoiExpansionCtx<'a> {
    top_interp: &'a Interp,
    top_per_amr: &'a [Vec<u32>],
    container_mask: u64,
    sub_admin_mask: u64,
    has_post_comma_container: bool,
    has_narrow_anchor: bool,
    has_unmapped_hn: bool,
    is_airport_focus_q: bool,
    airport_campus_rescue: bool,
    strict_full_override: bool,
    local_branch_only: bool,
    anchor_center: Option<(f64, f64)>,
    fla: f64,
    flo: f64,
}

fn select_poi_expansion_ctx<'a>(
    sctx: &ShardScoreCtx<'_>,
    plan: &'a ShardInterpPlan,
    require_full_token_match: bool,
    shard_closest_poi_dist_m: Option<f64>,
) -> Option<PoiExpansionCtx<'a>> {
    let tokens = sctx.tokens;
    let unit_mask = sctx.unit_mask;
    let amrs = sctx.amrs;
    let ent_map = sctx.ent_map;
    let first_comma_tok = first_clause_break(sctx.clause_break_mask);
    let (top_interp, top_per_amr) = plan
        .interp_entities
        .iter()
        .take(4)
        .find(|(it, per_amr)| {
            it.amr_indices.iter().zip(per_amr.iter()).any(|(&ai, hids)| {
                amrs[ai].exact
                    && (first_comma_tok < 2 || amrs[ai].start >= first_comma_tok)
                    && hids.iter().any(|hid| {
                        ent_map.get(hid).is_some_and(|e| {
                            matches!(
                                e.layer,
                                LAYER_LOCALITY
                                    | LAYER_MACROHOOD
                                    | LAYER_NEIGHBOURHOOD
                                    | LAYER_POSTALCODE
                            )
                        })
                    })
            })
        })
        .or_else(|| plan.interp_entities.first())?;

    let has_post_comma_container = first_comma_tok >= 2
        && top_interp
            .amr_indices
            .iter()
            .zip(top_per_amr.iter())
            .any(|(&amr_idx, hids)| {
                let amr = &amrs[amr_idx];
                amr.exact
                    && amr.start >= first_comma_tok
                    && hids.iter().any(|hid| {
                        ent_map
                            .get(hid)
                            .is_some_and(|e| is_admin_division_layer(e.layer))
                    })
            });

    let mut container_mask = 0u64;
    let mut sub_admin_mask = 0u64;
    let mut has_exact_non_container = false;
    let mut non_container_mask = 0u64;
    let mut single_nc_masks: Vec<u64> = Vec::new();
    let mut has_exact_street = false;
    let mut has_narrow_anchor = false;
    let mut post_comma_anchor: Option<(f64, f64, f64)> = None;

    for (&amr_idx, hids) in top_interp.amr_indices.iter().zip(top_per_amr.iter()) {
        let amr = &amrs[amr_idx];
        let is_pre_comma_poi_tok = has_post_comma_container && amr.start < first_comma_tok;
        let is_skipped_broad = hids.is_empty() && is_skipped_broad_admin(&amr.row, true);
        let any_container = !is_pre_comma_poi_tok
            && (is_skipped_broad
                || hids
                    .iter()
                    .any(|hid| ent_map.get(hid).is_some_and(|e| is_container_layer(e.layer))));
        let any_sub_admin = !is_pre_comma_poi_tok
            && !any_container
            && hids.iter().any(|hid| {
                ent_map
                    .get(hid)
                    .is_some_and(|e| matches!(e.layer, LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD))
            });
        if has_post_comma_container && amr.exact && amr.start >= first_comma_tok {
            for hid in hids {
                if let Some(e) = ent_map.get(hid) {
                    if matches!(e.layer, LAYER_LOCALITY..=LAYER_POSTALCODE) {
                        let score_r = (e.layer as f64) * 10.0 + e.popularity();
                        if post_comma_anchor.is_none_or(|(_, _, prev)| score_r > prev) {
                            post_comma_anchor = Some((e.lat, e.lon, score_r));
                        }
                    }
                }
            }
        }
        if amr.exact && any_container {
            container_mask |= amr.mask;
            if hids
                .iter()
                .any(|hid| ent_map.get(hid).is_some_and(|e| e.layer == LAYER_POSTALCODE))
            {
                has_narrow_anchor = true;
            }
        } else if amr.exact && any_sub_admin {
            sub_admin_mask |= amr.mask;
            has_narrow_anchor = true;
        } else if amr.exact
            && hids.iter().any(|hid| {
                ent_map.get(hid).is_some_and(|e| {
                    if e.layer == LAYER_STREET {
                        has_exact_street = true;
                    }
                    e.layer == LAYER_STREET || is_poi_layer(e.layer)
                })
            })
        {
            has_exact_non_container = true;
            non_container_mask |= amr.mask;
            single_nc_masks.push(amr.mask);
        }
    }

    if container_mask != 0 && sub_admin_mask != 0 {
        let remaining_after_sub: Vec<&str> = tokens
            .iter()
            .enumerate()
            .filter(|&(i, t)| {
                i < 64
                    && ((container_mask | sub_admin_mask | unit_mask) & (1u64 << i)) == 0
                    && !is_stopword(t)
                    && !is_unit_designator(t)
                    && !is_numeric_like(t)
                    && t.chars().count() >= 2
                    && t.chars().any(|c| c.is_alphabetic())
            })
            .map(|(_, t)| t.as_str())
            .collect();
        let remaining_only_generic = remaining_after_sub.is_empty()
            || remaining_after_sub
                .iter()
                .all(|&t| is_generic_facility_phrase(t) || is_generic_poi_descriptor(t));
        if !remaining_only_generic {
            container_mask |= sub_admin_mask;
        } else {
            has_exact_non_container = true;
            non_container_mask |= sub_admin_mask;
        }
    } else if sub_admin_mask != 0 {
        has_exact_non_container = true;
        non_container_mask |= sub_admin_mask;
    }

    let is_airport_focus_q = query_mentions_airport(tokens);
    let mut airport_campus_rescue = false;
    if container_mask == 0 {
        if is_airport_focus_q && plan.focus_expansion_center.is_some() {
            airport_campus_rescue = true;
        } else {
            return None;
        }
    }

    let has_unmapped_hn =
        !extract_unmapped_house_numbers(tokens, container_mask | unit_mask).is_empty();
    let mut strict_full_override = require_full_token_match;
    let mut local_branch_only = false;
    if has_exact_non_container && !airport_campus_rescue {
        if has_unmapped_hn || (sctx.is_intersection_query && has_exact_street) {
            return None;
        }
        if has_exact_street && !has_post_comma_container {
            if is_airport_focus_q {
                airport_campus_rescue = true;
            } else {
                return None;
            }
        }
        if !airport_campus_rescue {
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
            let covered_nc = if has_post_comma_container {
                single_nc_masks
                    .iter()
                    .map(|&m| (m & !(container_mask | unit_mask)).count_ones() as usize)
                    .max()
                    .unwrap_or(0)
            } else {
                (non_container_mask & !(container_mask | unit_mask)).count_ones() as usize
            };
            let remaining_nc = total_non_container.saturating_sub(covered_nc);
            if has_post_comma_container {
                if remaining_nc == 0 {
                    if is_airport_focus_q {
                        airport_campus_rescue = true;
                    } else if !has_exact_street
                        && shard_closest_poi_dist_m.is_some_and(|d| d > 2_500.0)
                    {
                        strict_full_override = true;
                        local_branch_only = true;
                    } else {
                        return None;
                    }
                } else if total_non_container < 3
                    || remaining_nc < 2
                    || (has_exact_street && total_non_container < 4)
                {
                    strict_full_override = true;
                }
            } else if total_non_container < 3 || remaining_nc < 2 {
                if is_airport_focus_q {
                    airport_campus_rescue = true;
                } else {
                    return None;
                }
            }
        }
    }

    let (interp_anchor, _, _) =
        compute_interp_anchor(top_interp, top_per_amr, amrs, ent_map, has_unmapped_hn);
    let anchor_center = post_comma_anchor
        .map(|(la, lo, _)| (la, lo))
        .or(interp_anchor)
        .or(plan.focus_expansion_center);
    let (fla, flo) = sctx.focus_pt.or(anchor_center)?;

    Some(PoiExpansionCtx {
        top_interp,
        top_per_amr,
        container_mask,
        sub_admin_mask,
        has_post_comma_container,
        has_narrow_anchor,
        has_unmapped_hn,
        is_airport_focus_q,
        airport_campus_rescue,
        strict_full_override,
        local_branch_only,
        anchor_center,
        fla,
        flo,
    })
}

fn score_token_f1_poi(
    q_toks: &[String],
    cand_norm: &str,
    container_toks: &[&str],
    local_tok_df: &HashMap<String, usize>,
    n_local_pois: usize,
    poi_tok_df: &HashMap<String, usize>,
) -> (f64, bool) {
    if q_toks.len() < 2 {
        return (0.0, false);
    }
    let e_toks: Vec<&str> = cand_norm
        .split_whitespace()
        .filter(|t| !is_stopword(t) && t.chars().count() >= 2)
        .collect();
    if e_toks.is_empty() {
        return (0.0, false);
    }
    let shard_eff_df = |tok: &str| -> usize {
        if let Some(&df) = poi_tok_df.get(tok) {
            df
        } else {
            let ldf = local_tok_df.get(tok).copied().unwrap_or(0);
            if ldf >= 3 { 5_000 } else { ldf }
        }
    };
    let tok_idf_w = |tok: &str| -> f64 {
        if !poi_tok_df.is_empty() {
            let df = shard_eff_df(tok);
            return (1.0 + (20_000.0 / (df as f64 + 1.0)).ln()).clamp(0.6, 8.0);
        }
        if n_local_pois < 12 {
            return 1.0;
        }
        let df = local_tok_df.get(tok).copied().unwrap_or(0);
        (1.0 + ((n_local_pois as f64 + 1.0) / (df as f64 + 1.0)).ln()).clamp(0.6, 5.0)
    };

    let mut q_matched = 0usize;
    let mut exact_q_matched = 0usize;
    let mut e_matched = vec![false; e_toks.len()];
    let mut dist_hit = false;
    let mut min_matched_df = usize::MAX;
    let mut min_unmatched_df = usize::MAX;
    let mut min_matched_sdf = usize::MAX;
    let mut min_unmatched_sdf = usize::MAX;
    let mut total_q_idf = 0.0f64;
    let mut matched_q_idf = 0.0f64;

    for qt in q_toks {
        let qdf = local_tok_df.get(qt.as_str()).copied().unwrap_or(0);
        let qsdf = shard_eff_df(qt.as_str());
        let qw = tok_idf_w(qt);
        total_q_idf += qw;
        let mut best_ei: Option<(usize, bool)> = None;
        for (ei, &et) in e_toks.iter().enumerate() {
            if e_matched[ei] {
                continue;
            }
            let exact = qt == et;
            let matched = exact
                || is_poi_civic_synonym(qt, et)
                || (qt.len() >= 3 && et.len() >= qt.len() + 2 && et.starts_with(qt.as_str()))
                || (et.len() >= 3 && qt.len() >= et.len() + 2 && qt.starts_with(et))
                || (qt.len() >= 7 && et.len() >= qt.len() + 2 && et.ends_with(qt.as_str()))
                || (et.len() >= 7 && qt.len() >= et.len() + 2 && qt.ends_with(et))
                || (qt.len() >= 4
                    && et.len() >= 4
                    && qt.len().abs_diff(et.len()) <= 2
                    && damerau_levenshtein_bounded(
                        qt,
                        et,
                        if qt.len().min(et.len()) <= 5 { 1 } else { 2 },
                    )
                    .is_some());
            if matched {
                best_ei = Some((ei, exact));
                if qt.len() >= 5 || texspace_text::contains_cjk(qt) {
                    dist_hit = true;
                }
                if exact {
                    break;
                }
            }
        }
        if let Some((ei, exact)) = best_ei {
            q_matched += 1;
            if exact {
                exact_q_matched += 1;
            }
            e_matched[ei] = true;
            min_matched_df = min_matched_df.min(qdf.min(local_tok_df.get(e_toks[ei]).copied().unwrap_or(0)));
            min_matched_sdf = min_matched_sdf.min(qsdf.min(shard_eff_df(e_toks[ei])));
            matched_q_idf += qw;
        } else {
            min_unmatched_df = min_unmatched_df.min(qdf);
            min_unmatched_sdf = min_unmatched_sdf.min(qsdf);
        }
    }

    let local_generic_coll = n_local_pois >= 15
        && q_toks.len() >= 3
        && q_matched < q_toks.len()
        && min_matched_df >= 10
        && min_unmatched_df <= 3
        && min_matched_df >= min_unmatched_df.saturating_mul(3).max(10);
    let shard_generic_coll = !poi_tok_df.is_empty()
        && q_toks.len() >= 3
        && q_matched < q_toks.len()
        && min_matched_sdf >= 150
        && min_unmatched_sdf <= 25
        && min_matched_sdf >= min_unmatched_sdf.saturating_mul(8).max(150);
    if local_generic_coll || shard_generic_coll {
        return (0.0, true);
    }
    if exact_q_matched == 0 || (q_toks.len() >= 3 && exact_q_matched < 2 && q_matched < q_toks.len())
    {
        return (0.0, false);
    }
    if exact_q_matched >= 2 {
        dist_hit = true;
    }
    if !dist_hit || q_matched == 0 {
        return (0.0, false);
    }
    let container_hits = e_toks
        .iter()
        .enumerate()
        .filter(|&(ei, et)| !e_matched[ei] && container_toks.contains(et))
        .count();
    let eff_e_len = (e_toks.len().saturating_sub(container_hits)).max(q_matched);
    let q_recall = q_matched as f64 / q_toks.len() as f64;
    let idf_q_recall = if total_q_idf > 0.0 {
        matched_q_idf / total_q_idf
    } else {
        q_recall
    };
    if n_local_pois >= 15 && q_toks.len() >= 3 && q_matched < q_toks.len() && idf_q_recall < 0.50 {
        return (0.0, true);
    }
    let eff_q_recall =
        if exact_q_matched >= 2 && (!poi_tok_df.is_empty() || n_local_pois >= 12) {
            q_recall.max(idf_q_recall)
        } else {
            q_recall
        };
    let e_prec = e_matched.iter().filter(|&&m| m).count() as f64 / eff_e_len as f64;
    let full_exact_2 = q_recall >= 0.99 && exact_q_matched >= 2 && dist_hit;
    let strong_long_civic = exact_q_matched >= 3 && q_matched >= 4 && dist_hit;
    let min_q_rec = if strong_long_civic { 0.54 } else { 0.60 };
    let min_e_prec = if full_exact_2 {
        0.30
    } else if strong_long_civic {
        0.50
    } else {
        0.45
    };
    if eff_q_recall < min_q_rec || e_prec < min_e_prec {
        return (0.0, false);
    }
    let f1 = 2.0 * eff_q_recall * e_prec / (eff_q_recall + e_prec);
    let sc = if f1 >= 0.62 {
        (0.82 + (f1 - 0.62) * 0.38).min(0.95)
    } else if strong_long_civic && f1 >= 0.56 {
        (0.83 + (f1 - 0.56) * 0.32).min(0.95)
    } else if full_exact_2 && f1 >= 0.46 {
        (0.83 + (f1 - 0.46) * 0.25).min(0.89)
    } else {
        0.0
    };
    (sc, false)
}

struct PoiScanConfig<'a> {
    uncovered: &'a [String],
    q_str: &'a str,
    q_is_ascii: bool,
    has_comma: bool,
    single_word_poi: bool,
    max_poi_dist_m: f64,
    container_toks: &'a [&'a str],
    local_tok_df: &'a HashMap<String, usize>,
    n_local_pois: usize,
}

/// Evaluate one candidate `focus_pois` entity against the uncovered POI tokens, returning
/// `Some((combined_score, raw_sim, base_norm, dist_m))` if it passes all precision gates.
fn score_focus_poi_candidate(
    sctx: &ShardScoreCtx<'_>,
    ctx: &PoiExpansionCtx<'_>,
    cfg: &PoiScanConfig<'_>,
    ent: &TxgEntity,
) -> Option<(f64, f64, String, f64)> {
    if ctx.airport_campus_rescue && ent.layer != LAYER_CAMPUS {
        return None;
    }
    let d_m = haversine_meters(ent.lat, ent.lon, ctx.fla, ctx.flo);
    if d_m > cfg.max_poi_dist_m {
        return None;
    }
    if is_commercial_or_overture_poi(ent)
        && ent.layer == LAYER_VENUE
        && ((ctx.sub_admin_mask != 0 && d_m > 3_500.0) || ent.name.len() > cfg.q_str.len() + 20)
    {
        return None;
    }
    let base_norm = normalize_attribute(&ent.name);
    if cfg.single_word_poi {
        let cand_words = base_norm.split_whitespace().count();
        if !cfg.has_comma && base_norm != cfg.q_str {
            let is_leading_brand_in_narrow = ctx.has_narrow_anchor
                && base_norm.split_whitespace().next() == Some(cfg.uncovered[0].as_str())
                && cand_words <= 3;
            if !is_leading_brand_in_narrow {
                return None;
            }
        }
        if cand_words >= 3
            && !ctx.has_narrow_anchor
            && base_norm.split_whitespace().next() != Some(cfg.uncovered[0].as_str())
        {
            return None;
        }
        if cand_words > 2 && !base_norm.split_whitespace().any(|w| w == cfg.uncovered[0]) {
            return None;
        }
        if ent.layer == LAYER_VENUE
            && cfg.uncovered[0].len() <= 5
            && !base_norm.split_whitespace().any(|w| w == cfg.uncovered[0])
        {
            return None;
        }
    }

    let mut s = score_focus_entity_match(cfg.uncovered, &base_norm, None);
    let mut paren_stripped_norm: Option<String> = None;
    if let Some(stripped) = strip_parentheticals(&ent.name) {
        let sn = normalize_attribute(&stripped);
        if !sn.is_empty() && sn != base_norm {
            s = s.max(score_focus_entity_match(cfg.uncovered, &sn, None));
            let (pf1, pgen) = score_token_f1_poi(
                cfg.uncovered,
                &sn,
                cfg.container_toks,
                cfg.local_tok_df,
                cfg.n_local_pois,
                sctx.poi_tok_df,
            );
            if !pgen && (!ctx.has_unmapped_hn || (cfg.uncovered.len() >= 3 && pf1 >= 0.86)) {
                s = s.max(pf1);
            }
            paren_stripped_norm = Some(sn);
        }
    }
    if cfg.single_word_poi
        && (cfg.has_comma || ctx.has_narrow_anchor)
        && !ctx.has_unmapped_hn
        && base_norm.split_whitespace().next() == Some(cfg.uncovered[0].as_str())
    {
        let wc = base_norm.split_whitespace().count();
        if wc == 1 {
            s = s.max(0.96);
        } else if wc <= 4 {
            s = s.max(0.89);
        }
    }
    let (f1_s, generic_only_coll) = score_token_f1_poi(
        cfg.uncovered,
        &base_norm,
        cfg.container_toks,
        cfg.local_tok_df,
        cfg.n_local_pois,
        sctx.poi_tok_df,
    );
    if generic_only_coll {
        return None;
    }
    if !ctx.has_unmapped_hn || (cfg.uncovered.len() >= 3 && f1_s >= 0.86) {
        s = s.max(f1_s);
    }
    if s < 0.85 && cfg.q_is_ascii && texspace_text::has_non_latin_script(&ent.name) {
        for rom in romanize_to_latin_variants(&ent.name) {
            let (rom_f1, rom_generic) = score_token_f1_poi(
                cfg.uncovered,
                &rom,
                cfg.container_toks,
                cfg.local_tok_df,
                cfg.n_local_pois,
                sctx.poi_tok_df,
            );
            if rom_generic {
                continue;
            }
            s = s.max(score_focus_entity_match(cfg.uncovered, &rom, None));
            if !ctx.has_unmapped_hn || (cfg.uncovered.len() >= 3 && rom_f1 >= 0.86) {
                s = s.max(rom_f1);
            }
        }
    }
    let exact_single_tok = cfg.single_word_poi
        && (cfg.uncovered[0].len() >= 5
            || ((cfg.has_comma || ctx.has_narrow_anchor) && cfg.uncovered[0].len() >= 3))
        && base_norm.split_whitespace().any(|w| w == cfg.uncovered[0]);
    if ctx.strict_full_override {
        let ewords: Vec<&str> = base_norm.split_whitespace().collect();
        let all_uncovered_present = cfg
            .uncovered
            .iter()
            .all(|qt| ewords.iter().any(|&et| qt == et || is_poi_civic_synonym(qt, et)));
        let min_strict_s =
            if ctx.local_branch_only && ewords.len() <= cfg.uncovered.len() + 2 {
                0.86
            } else {
                0.92
            };
        if !all_uncovered_present || s < min_strict_s {
            return None;
        }
    }
    let min_poi_sim = if cfg.single_word_poi {
        if exact_single_tok { 0.86 } else { 0.92 }
    } else {
        0.82
    };
    if s < min_poi_sim {
        return None;
    }
    if (ctx.sub_admin_mask != 0 || ctx.has_narrow_anchor)
        && ((is_commercial_or_overture_poi(ent)
            && ent.layer == LAYER_VENUE
            && s < 0.90
            && d_m > 2_000.0)
            || (s < 0.90 && d_m > 4_500.0))
    {
        return None;
    }
    let prox_b = if ctx.has_narrow_anchor || sctx.focus_pt.is_some() {
        0.09 / (1.0 + d_m / 1_500.0)
    } else {
        0.03 / (1.0 + d_m / 4_000.0)
    };
    let eff_word_count = paren_stripped_norm
        .as_deref()
        .unwrap_or(&base_norm)
        .split_whitespace()
        .count();
    let concise_pen = (eff_word_count.saturating_sub(cfg.uncovered.len()) as f64 * 0.012).min(0.06);
    let lead_align_adj = if cfg.uncovered.len() >= 2 {
        let starts_with_lead = base_norm.split_whitespace().next()
            == Some(cfg.uncovered[0].as_str())
            || paren_stripped_norm
                .as_deref()
                .and_then(|sn| sn.split_whitespace().next())
                == Some(cfg.uncovered[0].as_str());
        if starts_with_lead {
            0.025
        } else if ent.name.contains('&') {
            -0.025
        } else {
            0.0
        }
    } else {
        0.0
    };
    let layer_bonus = if matches!(ent.layer, LAYER_CAMPUS | LAYER_LANDMARK) {
        if ent.source == SOURCE_CANONICAL {
            0.11 + 0.05 * ent.popularity()
        } else if ent.source != SOURCE_OVERTURE && ent.popularity() > 0.54 {
            0.06
        } else if ent.source == SOURCE_OVERTURE {
            0.03
        } else {
            0.015
        }
    } else if ent.source != SOURCE_OVERTURE && ent.popularity() > 0.54 {
        0.02
    } else {
        0.0
    };
    Some((s + layer_bonus + prox_b + lead_align_adj - concise_pen, s, base_norm, d_m))
}

fn build_focus_poi_hit(
    sctx: &ShardScoreCtx<'_>,
    ctx: &PoiExpansionCtx<'_>,
    cfg: &PoiScanConfig<'_>,
    uncovered_mask: u64,
    winner: (&TxgEntity, f64, f64, String, f64),
) -> TxgHit {
    let (ent, combined_sim, raw_sim, best_norm, ent_dist_m) = winner;
    let single_word_partial_long_pen = if cfg.single_word_poi
        && best_norm != cfg.q_str
        && best_norm.split_whitespace().count() >= 3
    {
        1.6
    } else {
        0.0
    };
    let sim = combined_sim.clamp(0.75, 0.96);
    let covered_tokens = (ctx.container_mask | uncovered_mask).count_ones() as f64;
    let raw_coverage = (covered_tokens / sctx.meaningful_count).min(1.0);
    let coverage = if raw_sim < 0.90 {
        raw_coverage * raw_sim.clamp(0.78, 0.95)
    } else {
        raw_coverage
    };
    let mut comps = resolve_txg_admin_for_entity(
        sctx.macros,
        sctx.locals,
        ent.lat,
        ent.lon,
        ent.parent_admins,
        NO_ADMIN,
    );
    let all_matched_ents: Vec<&TxgEntity> = ctx
        .top_per_amr
        .iter()
        .flat_map(|hids| hids.iter().filter_map(|h| sctx.ent_map.get(h)))
        .collect();
    let matched_locs: Vec<String> = all_matched_ents
        .iter()
        .filter(|e| matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD))
        .map(|e| normalize_attribute(&e.name))
        .collect();
    let ent_subloc = sublocality_name(sctx.macros, ent).map(normalize_attribute);
    let ent_matches_any_loc = [
        comps.locality.as_deref().map(normalize_attribute),
        comps.neighbourhood.as_deref().map(normalize_attribute),
        ent_subloc,
    ]
    .into_iter()
    .flatten()
    .any(|el| {
        !el.is_empty()
            && matched_locs
                .iter()
                .any(|ml| el == *ml || norm_contains_phrase(&el, ml) || norm_contains_phrase(ml, &el))
    });
    let wrong_town_partial = !(ctx.is_airport_focus_q && ent.layer == LAYER_CAMPUS)
        && !matched_locs.is_empty()
        && !ent_matches_any_loc
        && ((ent_dist_m > 3_500.0 && raw_sim < 0.92)
            || (ent_dist_m > 12_000.0 && raw_sim < 0.97));
    enrich_components_from_matched(
        &mut comps,
        &all_matched_ents,
        sctx.si,
        sctx.macros,
        sctx.macro_poly_by_idx,
        ent.parent_admins[3],
        (ent.lat, ent.lon),
    );
    let label = format_address_label(&ent.name, &comps);
    let (bbox, geometry) = find_admin_bounds(sctx.macros, sctx.locals, ent);
    let anchor_b = if wrong_town_partial {
        0.0
    } else if ctx.local_branch_only {
        anchor_proximity_bonus(ctx.anchor_center, ent.lat, ent.lon, 2.6, 2.0)
    } else {
        anchor_proximity_bonus(ctx.anchor_center, ent.lat, ent.lon, 1.0, 12.0)
    };
    let poi_conflicting = collect_conflicting_tokens(
        sctx.tokens,
        ctx.container_mask | uncovered_mask,
        sctx.unit_mask,
    );
    let poi_compactness = (1.0 / ctx.top_interp.focus_area_sr.max(1e-11).sqrt())
        .ln()
        .clamp(0.0, 12.0)
        / 12.0;
    let far_partial_pen = if ctx.is_airport_focus_q && ent.layer == LAYER_CAMPUS {
        0.0
    } else if raw_sim < 0.96 && ent_dist_m > 8_000.0 && ctx.has_narrow_anchor {
        2.0
    } else if (raw_sim < 0.92 && ent_dist_m > 3_500.0 && ctx.sub_admin_mask != 0)
        || (raw_sim < 0.88 && ent_dist_m > 12_000.0)
    {
        1.1
    } else {
        0.0
    };
    let local_branch_prior_b = if ctx.local_branch_only && ent_dist_m <= 2_500.0 {
        1.2
    } else {
        0.0
    };
    let (score, confidence, rank_features) = score_candidate_with_features(&ScoreInputs {
        coverage,
        idf_sum: ctx.top_interp.idf_sum + 2.5,
        compactness: poi_compactness,
        entity_prior: (if !is_commercial_or_overture_poi(ent) {
            sim * 3.2 + layer_specificity_weight(ent.layer) * 2.0
        } else {
            sim * 3.0 + layer_specificity_weight(ent.layer) * 1.8
                - if raw_sim < 0.92 { 1.1 } else { 0.0 }
        }) + local_branch_prior_b
            - if wrong_town_partial { 1.5 } else { 0.0 }
            - far_partial_pen
            - single_word_partial_long_pen,
        admin_agree: if wrong_town_partial { 0.0 } else { 0.5 },
        anchor_bonus: anchor_b,
        avg_text_score: sim,
        min_text_score: sim,
        exact_amr_ratio: 0.5,
        focus_bias: focus_proximity_bias(sctx.focus_pt, ent.lat, ent.lon),
        conflicting_count: poi_conflicting.len(),
        match_level: layer_name(ent.layer),
        specificity: layer_specificity_weight(ent.layer),
        popularity: ent.popularity().max(0.4),
        num_amrs: ctx.top_interp.amr_indices.len() + 1,
        is_rescued: true,
        is_overture: is_commercial_or_overture_poi(ent),
        has_unmapped_hn: ctx.has_unmapped_hn,
        ..ScoreInputs::default()
    });
    TxgHit {
        label,
        name: ent.name.clone(),
        lat: ent.lat,
        lon: ent.lon,
        layer: layer_name(ent.layer).to_string(),
        match_level: layer_name(ent.layer).to_string(),
        confidence,
        score,
        shard_id: sctx.shard_id.to_string(),
        postcode: comps.postcode.clone(),
        matched_tokens: vec![normalize_attribute(&ent.name)],
        conflicting_tokens: poi_conflicting,
        components: Some(comps),
        bbox,
        geometry,
        rank_features,
        ..TxgHit::default()
    }
}

/// Pure TEXSPACE Section 5.5 focus-scoped lazy POI expansion using `score_focus_entity_match`
/// and IDF-weighted token F1 scoring over local Hilbert `POIS` / `POI_TOK` entities.
pub(super) fn try_txg_focus_scoped_poi_expansion(
    sctx: &ShardScoreCtx<'_>,
    plan: &ShardInterpPlan,
    require_full_token_match: bool,
    shard_closest_poi_dist_m: Option<f64>,
) -> Option<TxgHit> {
    let ctx = select_poi_expansion_ctx(sctx, plan, require_full_token_match, shard_closest_poi_dist_m)?;

    let has_cjk_container = sctx.tokens.iter().enumerate().any(|(i, t)| {
        i < 64 && (ctx.container_mask & (1u64 << i)) != 0 && texspace_text::contains_cjk(t)
    });
    let container_toks: Vec<&str> = sctx
        .tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| i < 64 && (ctx.container_mask & (1u64 << i)) != 0 && t.len() >= 2)
        .map(|(_, t)| t.as_str())
        .collect();
    let skip_mask = if ctx.airport_campus_rescue && !ctx.has_post_comma_container {
        sctx.unit_mask
    } else {
        ctx.container_mask | sctx.unit_mask
    };
    let mut uncovered: Vec<String> = Vec::new();
    let mut uncovered_mask = 0u64;
    for (i, t) in sctx.tokens.iter().enumerate() {
        if i >= 64
            || (skip_mask & (1u64 << i)) != 0
            || is_stopword(t)
            || is_unit_designator(t)
            || is_numeric_like(t)
            || !t.chars().any(|c| c.is_alphabetic())
        {
            continue;
        }
        uncovered.push(t.clone());
        uncovered_mask |= 1u64 << i;
    }
    let has_comma = sctx.trimmed.contains(',');
    if uncovered.is_empty() || (ctx.has_unmapped_hn && uncovered.len() < 2) {
        return None;
    }
    let q_str = uncovered.join(" ");
    let min_q_len = if has_comma || ctx.has_narrow_anchor { 3 } else { 5 };
    if !has_cjk_container && q_str.len() < min_q_len {
        return None;
    }
    let max_poi_dist_m = if ctx.local_branch_only {
        shard_closest_poi_dist_m
            .map(|d| (d * 0.65).min(3_500.0))
            .unwrap_or(3_000.0)
    } else if ctx.has_unmapped_hn {
        5_000.0
    } else if ctx.is_airport_focus_q {
        65_000.0
    } else {
        26_000.0
    };

    let mut local_tok_df: HashMap<String, usize> = HashMap::new();
    let mut n_local_pois = 0usize;
    if uncovered.len() >= 2 {
        for ent in sctx.focus_pois {
            if haversine_meters(ent.lat, ent.lon, ctx.fla, ctx.flo) > max_poi_dist_m {
                continue;
            }
            n_local_pois += 1;
            let en = normalize_attribute(&ent.name);
            let mut seen_toks: Vec<&str> = Vec::new();
            for t in en.split_whitespace() {
                if t.chars().count() >= 2 && !is_stopword(t) && !seen_toks.contains(&t) {
                    seen_toks.push(t);
                    *local_tok_df.entry(t.to_string()).or_insert(0) += 1;
                }
            }
        }
    }

    let cfg = PoiScanConfig {
        uncovered: &uncovered,
        q_str: &q_str,
        q_is_ascii: q_str.is_ascii(),
        has_comma,
        single_word_poi: !has_cjk_container && uncovered.len() == 1,
        max_poi_dist_m,
        container_toks: &container_toks,
        local_tok_df: &local_tok_df,
        n_local_pois,
    };

    let mut best: Option<(&TxgEntity, f64, f64, String, f64)> = None;
    let mut near_ties = 0usize;
    for ent in sctx.focus_pois {
        let Some((combined, raw_s, base_norm, d_m)) = score_focus_poi_candidate(sctx, &ctx, &cfg, ent)
        else {
            continue;
        };
        let same_brand_prefix = base_norm.starts_with(&q_str);
        match &best {
            None => {
                best = Some((ent, combined, raw_s, base_norm, d_m));
                near_ties = 1;
            }
            Some((prev_ent, prev_s, _, prev_norm, prev_d)) => {
                if combined > prev_s + 0.03 {
                    best = Some((ent, combined, raw_s, base_norm, d_m));
                    near_ties = 1;
                } else if (combined - prev_s).abs() <= 0.03 {
                    let campus_rad_m = if matches!(ent.layer, LAYER_LANDMARK | LAYER_CAMPUS)
                        && matches!(prev_ent.layer, LAYER_LANDMARK | LAYER_CAMPUS)
                    {
                        750.0
                    } else {
                        350.0
                    };
                    let same_chain =
                        haversine_meters(prev_ent.lat, prev_ent.lon, ent.lat, ent.lon) <= campus_rad_m
                            || prev_ent.name.eq_ignore_ascii_case(&ent.name)
                            || (same_brand_prefix
                                && prev_norm.starts_with(&q_str)
                                && (has_comma || ctx.has_narrow_anchor));
                    if same_chain {
                        let ent_canon = ent.source == SOURCE_CANONICAL;
                        let prev_canon = prev_ent.source == SOURCE_CANONICAL;
                        if (ent_canon && !prev_canon)
                            || (ent_canon == prev_canon
                                && (ent.popularity() > prev_ent.popularity() + 0.12
                                    || ((ent.popularity() - prev_ent.popularity()).abs() <= 0.12
                                        && d_m < *prev_d)))
                        {
                            best = Some((ent, combined, raw_s, base_norm, d_m));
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
    best.map(|winner| build_focus_poi_hit(sctx, &ctx, &cfg, uncovered_mask, winner))
}

/// Viewport-focused local POI & neighbourhood matcher for short non-address queries (`"City Hall"`,
/// `"Hilton"`, `"Richmond"`) when `focus_pt` is set and no exact candidate sits within 5 km.
pub(super) fn try_txg_viewport_local_place_match(
    sctx: &ShardScoreCtx<'_>,
    focus_pt: (f64, f64),
) -> Option<TxgHit> {
    let (fla, flo) = focus_pt;
    let q_norm = normalize_attribute(sctx.trimmed);
    let q_toks: Vec<&str> = q_norm
        .split_whitespace()
        .filter(|t| t.len() >= 2 && !is_stopword(t))
        .collect();
    if q_toks.is_empty() {
        return None;
    }

    enum LocalMatch<'a> {
        Poi(&'a TxgEntity),
        Admin(&'a TxgAdmin),
    }

    let mut best: Option<(f64, LocalMatch<'_>)> = None;
    let skip_viewport_pois = sctx.cross_shard_major_macro_norms.contains(q_norm.as_str())
        || sctx.has_cross_shard_major_iata;
    if !skip_viewport_pois {
        for e in sctx.focus_pois {
            let d_m = haversine_meters(fla, flo, e.lat, e.lon);
            if d_m > 8_000.0 {
                continue;
            }
            let en = normalize_attribute(&e.name);
            if en.is_empty() {
                continue;
            }
            let ewords: Vec<&str> = en.split_whitespace().collect();
            if !q_toks.iter().all(|qt| ewords.contains(qt)) {
                continue;
            }
            let prox = 2.6 / (1.0 + (d_m / 1000.0) / 1.5);
            let auth = if !is_commercial_or_overture_poi(e) { 0.45 } else { 0.0 }
                + if matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS) { 0.35 } else { 0.0 };
            let conciseness = (q_toks.len() as f64 / ewords.len().max(1) as f64) * 0.8;
            let rank = prox
                + e.popularity() * 1.4
                + auth
                + conciseness
                + if norm_contains_phrase(&en, &q_norm) || en == q_norm { 0.7 } else { 0.0 }
                + if en.starts_with(&q_norm) { 0.35 } else { 0.0 };
            if best.as_ref().is_none_or(|(br, _)| rank > *br) {
                best = Some((rank, LocalMatch::Poi(e)));
            }
        }
    }
    for a in sctx.locals {
        if !matches!(a.layer, LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD) {
            continue;
        }
        let d_m = haversine_meters(fla, flo, a.lat, a.lon);
        let inside = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, fla, flo));
        if !inside && d_m > 6_000.0 {
            continue;
        }
        let an = normalize_attribute(&a.name);
        if an.is_empty() {
            continue;
        }
        let awords: Vec<&str> = an.split_whitespace().collect();
        if !q_toks.iter().all(|qt| awords.contains(qt)) {
            continue;
        }
        let d_km = if inside { 0.0 } else { d_m / 1000.0 };
        let rank = 2.8 / (1.0 + d_km / 1.5)
            + a.popularity() * 1.5
            + 0.55
            + (q_toks.len() as f64 / awords.len().max(1) as f64) * 0.9
            + if norm_contains_phrase(&an, &q_norm) || an == q_norm { 0.7 } else { 0.0 }
            + if an.starts_with(&q_norm) { 0.35 } else { 0.0 };
        if best.as_ref().is_none_or(|(br, _)| rank > *br) {
            best = Some((rank, LocalMatch::Admin(a)));
        }
    }

    let (_, winner) = best?;
    let (name, lat, lon, layer, pop, comps, bbox, geometry, is_overture, base_prior, text_s, exact_r) =
        match winner {
            LocalMatch::Poi(ent) => {
                let comps = resolve_txg_admin_for_entity(
                    sctx.macros,
                    sctx.locals,
                    ent.lat,
                    ent.lon,
                    ent.parent_admins,
                    NO_ADMIN,
                );
                let (bbox, geometry) = find_admin_bounds(sctx.macros, sctx.locals, ent);
                (
                    ent.name.as_str(),
                    ent.lat,
                    ent.lon,
                    ent.layer,
                    ent.popularity(),
                    comps,
                    bbox,
                    geometry,
                    ent.source == SOURCE_OVERTURE,
                    3.1,
                    0.94,
                    0.90,
                )
            }
            LocalMatch::Admin(admin) => {
                let mut comps =
                    resolve_txg_admin_for_point(sctx.macros, sctx.locals, admin.lat, admin.lon);
                comps.neighbourhood = Some(admin.name.clone());
                let bbox = admin.geometry.as_ref().and_then(admin_geom_bbox);
                let geometry = admin
                    .geometry
                    .as_ref()
                    .and_then(|g| geometry_to_compact_geojson(g, 16));
                (
                    admin.name.as_str(),
                    admin.lat,
                    admin.lon,
                    admin.layer,
                    admin.popularity(),
                    comps,
                    bbox,
                    geometry,
                    false,
                    3.3,
                    0.95,
                    0.95,
                )
            }
        };
    let label = format_address_label(name, &comps);
    let (score, confidence, rank_features) = score_candidate_with_features(&ScoreInputs {
        coverage: 1.0,
        idf_sum: 8.0,
        compactness: 0.6,
        entity_prior: base_prior + pop * 1.5,
        avg_text_score: text_s,
        min_text_score: text_s,
        exact_amr_ratio: exact_r,
        focus_bias: focus_proximity_bias(Some(focus_pt), lat, lon),
        match_level: layer_name(layer),
        specificity: layer_specificity_weight(layer),
        popularity: pop,
        num_amrs: sctx.tokens.len().max(1),
        is_rescued: true,
        is_overture,
        ..ScoreInputs::default()
    });
    Some(TxgHit {
        label,
        name: name.to_string(),
        lat,
        lon,
        layer: layer_name(layer).to_string(),
        match_level: layer_name(layer).to_string(),
        confidence,
        score,
        shard_id: sctx.shard_id.to_string(),
        postcode: comps.postcode.clone(),
        matched_tokens: vec![normalize_attribute(name)],
        components: Some(comps),
        bbox,
        geometry,
        rank_features,
        ..TxgHit::default()
    })
}

#[inline]
fn is_valid_poi_word(t: &str, check_unit: bool) -> bool {
    let is_cjk = texspace_text::contains_cjk(t);
    ((is_cjk && t.chars().count() >= 2) || (!is_cjk && t.chars().count() >= 4))
        && !t.bytes().all(|b| b.is_ascii_digit())
        && !is_stopword(t)
        && (!check_unit || !is_unit_designator(t))
        && !is_bare_street_affix(t)
        && !is_directional(t)
}

#[inline]
fn extract_entity_poi_tokens(en: &str) -> Vec<&str> {
    en.split_whitespace()
        .filter(|t| {
            let is_cjk = texspace_text::contains_cjk(t);
            ((is_cjk && t.chars().count() >= 2) || (!is_cjk && t.chars().count() >= 4))
                && !is_stopword(t)
                && !is_bare_street_affix(t)
        })
        .collect()
}

/// Pinpoint a house-number-less or unmapped-HN street hit to an exact co-located `POI_TOK` building
/// sitting physically along the matched street (`<= 180-220 m` from the polyline).
pub(super) fn snap_street_to_colocated_poi(
    sctx: &ShardScoreCtx<'_>,
    segs: &[&TxgEntity],
    uncovered_toks: &[String],
    allow_ctx: bool,
    anchor_center: Option<(f64, f64)>,
    max_from_hit: Option<(f64, f64, f64)>,
) -> Option<(f64, f64)> {
    if segs.is_empty() || sctx.focus_pois.is_empty() || uncovered_toks.is_empty() {
        return None;
    }
    let st_words: Vec<String> = segs
        .iter()
        .take(4)
        .flat_map(|s| {
            normalize_attribute(&s.name)
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect();
    let mut q_dist: Vec<&str> = Vec::new();
    for t in uncovered_toks {
        if is_valid_poi_word(t, false)
            && !st_words.iter().any(|sw| sw == t)
            && !q_dist.contains(&t.as_str())
        {
            q_dist.push(t.as_str());
        }
    }
    if q_dist.is_empty() {
        return None;
    }
    let mut q_ctx: Vec<&str> = Vec::new();
    if allow_ctx {
        for t in sctx.tokens {
            if is_valid_poi_word(t, false)
                && !q_dist.contains(&t.as_str())
                && !q_ctx.contains(&t.as_str())
            {
                q_ctx.push(t.as_str());
            }
        }
    }
    let mut best: Option<(f64, f64, (f64, f64))> = None;
    for ent in sctx.focus_pois {
        if !is_poi_layer(ent.layer) {
            continue;
        }
        if max_from_hit.is_some_and(|(hla, hlo, hmax)| haversine_meters(hla, hlo, ent.lat, ent.lon) > hmax)
            || anchor_center
                .is_some_and(|(ala, alo)| haversine_meters(ala, alo, ent.lat, ent.lon) > 8_500.0)
        {
            continue;
        }
        let max_st_d = if matches!(ent.layer, LAYER_CAMPUS | LAYER_LANDMARK) { 220.0 } else { 180.0 };
        let d_st = min_dist_to_street_segs(ent.lat, ent.lon, segs);
        if d_st > max_st_d {
            continue;
        }
        let en = normalize_attribute(&ent.name);
        let e_toks = extract_entity_poi_tokens(&en);
        if e_toks.is_empty() {
            continue;
        }
        let mut matched_uncov = 0usize;
        let mut matched_ctx = 0usize;
        let mut exact_rare_single = false;
        let mut has_rare = false;
        let mut idf_sum = 0.0f64;
        for &qt in &q_dist {
            let exact_hit = e_toks.contains(&qt);
            let fuzzy_hit = !exact_hit
                && qt.chars().count() >= 5
                && !texspace_text::contains_cjk(qt)
                && e_toks.iter().any(|&et| {
                    et.chars().count() >= 5
                        && qt.chars().count().abs_diff(et.chars().count()) <= 1
                        && damerau_levenshtein_bounded(qt, et, 1).is_some()
                });
            if exact_hit || fuzzy_hit {
                matched_uncov += 1;
                if let Some(&df) = sctx.poi_tok_df.get(qt) {
                    if df <= 150 {
                        has_rare = true;
                    }
                    if exact_hit && df <= 25 && qt.chars().count() >= 6 && e_toks.len() == 1 {
                        exact_rare_single = true;
                    }
                    idf_sum += ((20_000.0 / (df as f64 + 1.0)).ln()).max(0.5);
                } else {
                    idf_sum += 0.5;
                }
            }
        }
        if matched_uncov >= 1 && has_rare {
            for &ct in &q_ctx {
                if e_toks.contains(&ct) {
                    matched_ctx += 1;
                    idf_sum += 0.75;
                }
            }
        }
        let matched = matched_uncov + matched_ctx;
        let qualified =
            (matched >= 2 && matched_uncov >= 1 && has_rare && matched * 100 >= e_toks.len() * 50)
                || (exact_rare_single && d_st <= 120.0);
        if qualified
            && best.is_none_or(|(bi, bd, _)| {
                idf_sum > bi + 0.5 || ((idf_sum - bi).abs() <= 0.5 && d_st < -bd)
            })
        {
            best = Some((idf_sum, -d_st, (ent.lat, ent.lon)));
        }
    }
    best.map(|(_, _, pt)| pt)
}

/// High-precision co-located venue/landmark fallback for messy web addresses whose street was
/// completely unmapped (`postalcode`/`locality` fallback only), strictly capping confidence `<= 0.60`.
pub(super) fn try_txg_address_poi_fallback(
    sctx: &ShardScoreCtx<'_>,
    plan: &ShardInterpPlan,
    best_coarse_score: f64,
) -> Option<TxgHit> {
    let (top_interp, top_per_amr) = plan.interp_entities.first()?;
    let mut container_mask = 0u64;
    for (&ai, hids) in top_interp.amr_indices.iter().zip(top_per_amr.iter()) {
        let amr = &sctx.amrs[ai];
        let is_container = hids.is_empty()
            || hids.iter().any(|hid| {
                sctx.ent_map.get(hid).is_some_and(|e| {
                    is_admin_or_subadmin_layer(e.layer) || e.layer == LAYER_POSTALCODE
                })
            });
        if amr.exact && is_container {
            container_mask |= amr.mask;
        }
    }
    if container_mask == 0 {
        return None;
    }
    let (anchor_opt, _, _) =
        compute_interp_anchor(top_interp, top_per_amr, sctx.amrs, sctx.ent_map, true);
    let (ala, alo) = anchor_opt.or(plan.focus_expansion_center)?;
    let has_addr_struct = !sctx.query_postcodes.is_empty()
        || sctx
            .tokens
            .iter()
            .any(|t| is_bare_street_affix(t) || attr_has_street_suffix(t));
    if !has_addr_struct {
        return None;
    }
    let mut q_dist: Vec<&str> = Vec::new();
    let mut q_ctx: Vec<&str> = Vec::new();
    for (i, t) in sctx.tokens.iter().enumerate() {
        if i >= 64 || (sctx.unit_mask & (1u64 << i)) != 0 || !is_valid_poi_word(t, true) {
            continue;
        }
        if (container_mask & (1u64 << i)) != 0 {
            if !q_ctx.contains(&t.as_str()) {
                q_ctx.push(t.as_str());
            }
        } else if !q_dist.contains(&t.as_str()) {
            q_dist.push(t.as_str());
        }
    }
    if q_dist.is_empty() || q_dist.len() + q_ctx.len() < 2 {
        return None;
    }

    let mut best: Option<(f64, f64, &TxgEntity)> = None;
    for ent in sctx.focus_pois {
        if !is_poi_layer(ent.layer) {
            continue;
        }
        let d_m = haversine_meters(ala, alo, ent.lat, ent.lon);
        if d_m > 12_000.0 {
            continue;
        }
        let en = normalize_attribute(&ent.name);
        let e_toks = extract_entity_poi_tokens(&en);
        if e_toks.len() < 2 {
            continue;
        }
        let mut matched_uncov = 0usize;
        let mut matched_ctx = 0usize;
        let mut has_rare = false;
        let mut idf_sum = 0.0f64;
        for &et in &e_toks {
            let matched_qt = q_dist.iter().copied().find(|&qt| {
                qt == et
                    || (qt.chars().count() >= 6
                        && et.chars().count() >= 6
                        && !texspace_text::contains_cjk(qt)
                        && qt.chars().count().abs_diff(et.chars().count()) <= 1
                        && damerau_levenshtein_bounded(qt, et, 1).is_some())
            });
            if let Some(qt) = matched_qt {
                matched_uncov += 1;
                if let Some(&df) = sctx.poi_tok_df.get(qt).or_else(|| sctx.poi_tok_df.get(et)) {
                    if df <= 60 {
                        has_rare = true;
                    }
                    idf_sum += ((20_000.0 / (df as f64 + 1.0)).ln()).max(0.5);
                } else {
                    idf_sum += 0.5;
                }
            } else if q_ctx.contains(&et) {
                matched_ctx += 1;
                idf_sum += 0.75;
            }
        }
        let matched = matched_uncov + matched_ctx;
        if matched >= 2 && matched_uncov >= 1 && has_rare && matched * 100 >= e_toks.len() * 65 {
            if d_m > 8_000.0 {
                let cand_comps = resolve_txg_admin_for_entity(
                    sctx.macros,
                    sctx.locals,
                    ent.lat,
                    ent.lon,
                    ent.parent_admins,
                    NO_ADMIN,
                );
                let exact_pc = !sctx.query_postcodes.is_empty()
                    && cand_comps.postcode.as_deref().is_some_and(|pc| {
                        postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Exact
                    });
                if !exact_pc {
                    continue;
                }
            }
            if best.is_none_or(|(bi, bd, _)| {
                idf_sum > bi + 0.5 || ((idf_sum - bi).abs() <= 0.5 && d_m < bd)
            }) {
                best = Some((idf_sum, d_m, ent));
            }
        }
    }

    let (idf_sum, _, ent) = best?;
    let comps = resolve_txg_admin_for_entity(
        sctx.macros,
        sctx.locals,
        ent.lat,
        ent.lon,
        ent.parent_admins,
        NO_ADMIN,
    );
    if !sctx.query_postcodes.is_empty()
        && comps.postcode.as_deref().is_some_and(|pc| {
            postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Conflict
        })
    {
        return None;
    }
    let label = format_address_label(&ent.name, &comps);
    let score = ((best_coarse_score + 0.35 + (idf_sum * 0.05).min(0.45)) * 1000.0).round() / 1000.0;
    let confidence = ((score / 10.5).clamp(0.25, 0.60) * 1000.0).round() / 1000.0;
    Some(TxgHit {
        label,
        name: ent.name.clone(),
        lat: ent.lat,
        lon: ent.lon,
        layer: layer_name(ent.layer).to_string(),
        match_level: layer_name(ent.layer).to_string(),
        confidence,
        score,
        shard_id: sctx.shard_id.to_string(),
        postcode: comps.postcode.clone(),
        matched_tokens: vec![normalize_attribute(&ent.name)],
        components: Some(comps),
        ..TxgHit::default()
    })
}
