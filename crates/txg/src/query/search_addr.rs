//! Street intersection, pooled house-number address resolution, and rescued-street candidate scoring.

use std::collections::{BTreeMap, HashMap};

use texspace_spatial::{Footprint, haversine_meters};
use texspace_text::query_parse::*;
use texspace_text::{
    decompound_street_variants, is_bare_street_affix, is_unambiguous_street_prefix,
    normalize_attribute, strip_directional_affix, strip_romance_street_connectors,
};

use super::admin::*;
use super::house::*;
use super::rank::*;
use super::search::{InterpScoreCtx, ShardScoreCtx};
use super::search_poi_expand::snap_street_to_colocated_poi;
use super::search_rescue::RescuedStreet;
use super::types::*;
use crate::codec::NO_ADMIN;
use crate::format::*;

pub(super) fn has_intersection_connector(raw: &str, tokens: &[String]) -> bool {
    if raw.contains(" & ") || raw.contains(" @ ") || raw.contains(" / ") {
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

/// 0. Emit exact geometric cross-street intersection candidates (`"Market St & 4th St, San Francisco"`).
pub(super) fn emit_intersection_candidates(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    candidates: &mut Vec<TxgHit>,
) -> bool {
    let street_groups: Vec<(usize, Vec<&TxgEntity>)> = ictx
        .interp
        .amr_indices
        .iter()
        .zip(ictx.entities_per_amr.iter())
        .filter_map(|(&ai, group)| {
            let streets: Vec<&TxgEntity> = group
                .iter()
                .copied()
                .filter(|e| e.layer == LAYER_STREET)
                .collect();
            (!streets.is_empty()).then_some((ai, streets))
        })
        .collect();
    if street_groups.len() < 2 {
        return false;
    }

    let mut ix_cands: Vec<(usize, usize, &TxgEntity, &TxgEntity, f64, f64, f64)> = Vec::new();
    for i in 0..street_groups.len() {
        for j in (i + 1)..street_groups.len() {
            let mut raw_ix: Vec<(&TxgEntity, &TxgEntity, f64, f64, f64)> = Vec::new();
            collect_txg_street_intersections(
                sctx.si,
                &street_groups[i].1,
                &street_groups[j].1,
                sctx.addr_by_street,
                &mut raw_ix,
            );
            for (s1, s2, la, lo, d) in raw_ix {
                ix_cands.push((street_groups[i].0, street_groups[j].0, s1, s2, la, lo, d));
            }
        }
    }
    if ix_cands.is_empty() {
        return false;
    }

    let has_real_anchor = ictx.anchor_rank > 0 || ictx.interp.amr_indices.len() > 1;
    let eff_anchor = has_real_anchor
        .then_some(ictx.anchor_center)
        .flatten()
        .or(sctx.focus_pt);
    let dist_rank = |la: f64, lo: f64, dist_m: f64| -> f64 {
        let da = eff_anchor
            .map(|(ala, alo)| haversine_meters(la, lo, ala, alo) / 1000.0)
            .unwrap_or(0.0);
        da + dist_m / 200.0
    };
    ix_cands.sort_by(|a, b| dist_rank(a.4, a.5, a.6).total_cmp(&dist_rank(b.4, b.5, b.6)));

    // Evaluate admin agreement before capping so `"Market St & 8th St, San Francisco"` never gets
    // crowded out by `"Market St & 8th St, Oakland"`.
    let mut scored_ix = Vec::new();
    for (ai1, ai2, s1, s2, ix_lat, ix_lon, dist_m) in ix_cands.into_iter().take(24) {
        if dist_m > 220.0 {
            continue;
        }
        let comps = resolve_txg_admin_for_entity(
            sctx.macros,
            sctx.locals,
            ix_lat,
            ix_lon,
            s1.parent_admins,
            NO_ADMIN,
        );
        let s1_subloc = sublocality_name(sctx.macros, s1);
        let admin_agree =
            admin_agreement_bonus_with_sub(ictx.all_matched_ents, &comps, s1_subloc);
        scored_ix.push((ai1, ai2, s1, s2, ix_lat, ix_lon, dist_m, comps, admin_agree));
    }
    scored_ix.sort_by(|a, b| {
        b.8.total_cmp(&a.8)
            .then_with(|| dist_rank(a.4, a.5, a.6).total_cmp(&dist_rank(b.4, b.5, b.6)))
    });

    let mut emitted = false;
    for (ai1, ai2, s1, s2, ix_lat, ix_lon, dist_m, mut comps, admin_agree) in
        scored_ix.into_iter().take(6)
    {
        enrich_components_from_matched(
            &mut comps,
            ictx.all_matched_ents,
            sctx.si,
            sctx.macros,
            sctx.macro_poly_by_idx,
            s1.parent_admins[3],
            (ix_lat, ix_lon),
        );
        let name = format!("{} & {}", s1.name, s2.name);
        comps.street = Some(name.clone());
        let label = format_address_label(&name, &comps);
        let conflicting_toks =
            collect_conflicting_tokens(sctx.tokens, ictx.verified_mask, sctx.unit_mask);
        let ix_has_admin_amr = ictx
            .all_matched_ents
            .iter()
            .any(|e| is_admin_or_subadmin_layer(e.layer) || e.layer == LAYER_POSTALCODE);
        let unanchored_ix_pen = if !conflicting_toks.is_empty() && !ix_has_admin_amr {
            3.2
        } else {
            0.0
        };
        let coverage = (ictx.verified_mask.count_ones() as f64).min(sctx.meaningful_count)
            / sctx.meaningful_count;
        let anchor_b = if has_real_anchor {
            anchor_proximity_bonus(ictx.anchor_center, ix_lat, ix_lon, 1.6, 3.0)
        } else {
            0.0
        };
        let pc_adj = postcode_score_adjust(None, comps.postcode.as_deref(), sctx.query_postcodes);
        let pair_dir_and_name = |ai: usize, st: &TxgEntity| -> (f64, f64) {
            let amr = &sctx.amrs[ai];
            let sn = normalize_attribute(&st.name);
            let q_slice = sctx.tokens[amr.start..amr.start + amr.len].join(" ");
            let qd = extract_street_directional(&q_slice)
                .or_else(|| extract_street_directional(&amr.row.norm));
            let sd = extract_street_directional(&sn);
            let dir_a = match (qd, sd) {
                (Some(q), Some(s)) if q == s => 0.35,
                (Some(q), Some(s)) if are_opposite_directionals(q, s) => -0.85,
                (Some(_), Some(_)) => -0.45,
                _ => 0.0,
            };
            let nm_a = if sn == amr.row.norm {
                0.25
            } else if qd.is_none() && sd.is_some() {
                -0.18
            } else {
                0.0
            };
            (dir_a, nm_a)
        };
        let (d1, n1) = pair_dir_and_name(ai1, s1);
        let (d2, n2) = pair_dir_and_name(ai2, s2);
        let ix_tightness = 4.10 - (dist_m / 220.0).min(1.0) * 0.85;
        let (score, confidence, rank_features) = score_candidate_with_features(&ScoreInputs {
            coverage,
            idf_sum: ictx.verified_idf,
            compactness: ictx.compactness,
            entity_prior: 1.4 + n1 + n2,
            precision_boost: ix_tightness - unanchored_ix_pen,
            admin_agree,
            anchor_bonus: anchor_b,
            postcode_adj: pc_adj,
            dir_adj: d1 + d2,
            avg_text_score: ictx.avg_text_score,
            min_text_score: ictx.min_text_score,
            exact_amr_ratio: ictx.exact_amr_ratio,
            focus_bias: focus_proximity_bias(sctx.focus_pt, ix_lat, ix_lon),
            dropped_zip_penalty: ictx.dropped_zip_penalty,
            conflicting_count: conflicting_toks.len(),
            match_level: "intersection",
            specificity: 0.96,
            popularity: s1.popularity().max(s2.popularity()),
            num_amrs: ictx.interp.amr_indices.len(),
            ..ScoreInputs::default()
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
            shard_id: sctx.shard_id.to_string(),
            unit: sctx.unit_display.map(str::to_string),
            postcode: comps.postcode.clone(),
            matched_tokens: ictx.matched_toks.to_vec(),
            conflicting_tokens: conflicting_toks,
            components: Some(comps),
            zoom: Some(16.0),
            rank_features,
            ..TxgHit::default()
        });
        emitted = true;
    }
    emitted
}

struct StreetAmrCtx<'a> {
    amr: &'a MatchedAmr,
    amr_norm: &'a str,
    amr_has_suffix: bool,
    amr_strip_dir: Option<String>,
    amr_decomp: Vec<String>,
    q_dir: Option<&'static str>,
    dir_outside: bool,
    group_has_primary: bool,
    group_has_macro_admin: bool,
    has_admin_amr: bool,
}

impl StreetAmrCtx<'_> {
    fn is_primary_seg(&self, st: &TxgEntity) -> bool {
        let en = normalize_attribute(&st.name);
        en == self.amr_norm
            || strip_directional_affix(&en).as_deref() == Some(self.amr_norm)
            || self.amr_strip_dir.as_deref() == Some(en.as_str())
            || strip_romance_street_connectors(&en).as_deref() == Some(self.amr_norm)
            || strip_romance_street_connectors(self.amr_norm).as_deref() == Some(en.as_str())
            || pack_entity_aliases(9, &en).iter().any(|a| a == self.amr_norm)
            || decompound_street_variants(&en)
                .iter()
                .any(|a| a == self.amr_norm)
            || self.amr_decomp.iter().any(|a| a == &en)
    }
}

struct HnSpanPlan {
    hn_cands: Vec<String>,
    display_hn: String,
    extra_mask: u64,
    credited_street_prefix: bool,
}

fn build_hn_span_plan(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    amr: &MatchedAmr,
    tok_idx: usize,
    hn: &str,
    has_leading_hn: bool,
    consumed_range_end_mask: &mut u64,
) -> Option<HnSpanPlan> {
    if tok_idx < 64 && (*consumed_range_end_mask & (1u64 << tok_idx)) != 0 {
        return None;
    }
    if !is_house_number_adjacent_masked(sctx.tokens, tok_idx, amr.start, amr.len, sctx.unit_mask) {
        return None;
    }
    let interp_already_has_zip = (ictx.verified_mask & sctx.query_zip_mask) != 0;
    if tok_idx >= amr.start + amr.len
        && tok_idx < 64
        && (sctx.query_zip_mask & (1u64 << tok_idx)) != 0
        && (has_leading_hn || (!interp_already_has_zip && hn.len() >= 5))
    {
        return None;
    }
    // Skip secondary trailing apartment/unit number (`25/4`, `11a/2`, `47-2`) as a standalone HN
    // ONLY when literally joined by `/` or `-` to an immediately preceding building number.
    if tok_idx > amr.start + amr.len
        && (tok_idx - 1 < 64 && (sctx.clause_break_mask & (1u64 << (tok_idx - 1))) == 0)
        && ictx.unmapped_hns.iter().any(|(pi, _)| *pi == tok_idx - 1)
        && is_house_number_adjacent_masked(
            sctx.tokens,
            tok_idx - 1,
            amr.start,
            amr.len,
            sctx.unit_mask,
        )
    {
        let prev_t = &sctx.tokens[tok_idx - 1];
        let cur_t = &sctx.tokens[tok_idx];
        if sctx.trimmed_low.contains(&format!("{prev_t}/{cur_t}"))
            || sctx.trimmed_low.contains(&format!("{prev_t}-{cur_t}"))
        {
            return None;
        }
    }

    let (eff_hn, unit_extra) = effective_housenumber_for_street_span(
        sctx.tokens,
        tok_idx,
        hn,
        amr.start,
        amr.len,
        sctx.clause_break_mask,
    );
    let range_opt = parse_adjacent_house_range_span(
        sctx.tokens,
        tok_idx,
        amr.start,
        amr.len,
        200,
        sctx.clause_break_mask,
        ictx.verified_mask | sctx.unit_mask,
    );
    let mut hn_cands = collect_street_hn_candidates(
        sctx.tokens,
        tok_idx,
        hn,
        amr.start,
        amr.len,
        sctx.clause_break_mask,
        ictx.verified_mask | sctx.unit_mask,
    );
    let mut extra_mask = if tok_idx < 64 { 1u64 << tok_idx } else { 0 };
    if unit_extra > 0 && (tok_idx + 1) < 64 {
        extra_mask |= 1u64 << (tok_idx + 1);
    }
    if let Some((_, _, end_idx)) = &range_opt {
        if *end_idx < 64 {
            extra_mask |= 1u64 << *end_idx;
            *consumed_range_end_mask |= 1u64 << *end_idx;
        }
    }
    // Trailing European `<building>/<apt>` or `<building>-<apt>` (`25/4`, `47-2`, `846/1`).
    if tok_idx >= amr.start + amr.len
        && range_opt.is_none()
        && unit_extra == 0
        && (tok_idx < 64 && (sctx.clause_break_mask & (1u64 << tok_idx)) == 0)
        && tok_idx + 1 < sctx.tokens.len()
        && (tok_idx + 1 < 64
            && ((ictx.verified_mask | sctx.unit_mask | sctx.query_zip_mask)
                & (1u64 << (tok_idx + 1)))
                == 0)
    {
        let nxt = &sctx.tokens[tok_idx + 1];
        let nxt_ok = !nxt.is_empty()
            && nxt.len() <= 4
            && nxt.bytes().all(|b| b.is_ascii_alphanumeric())
            && (nxt.bytes().any(|b| b.is_ascii_digit()) || nxt.len() == 1);
        if nxt_ok {
            let slash_pair = format!("{}/{}", sctx.tokens[tok_idx], nxt);
            let dash_pair = format!("{}-{}", sctx.tokens[tok_idx], nxt);
            if sctx.trimmed_low.contains(&slash_pair) {
                if !hn_cands.contains(&slash_pair) {
                    hn_cands.insert(0, slash_pair);
                }
                extra_mask |= 1u64 << (tok_idx + 1);
            } else if sctx.trimmed_low.contains(&dash_pair) {
                if !hn_cands.contains(&dash_pair) {
                    hn_cands.insert(0, dash_pair);
                }
                extra_mask |= 1u64 << (tok_idx + 1);
            }
        }
    }
    // Credit an immediately-preceding uncovered unambiguous street-type prefix (`"ul."`, `"Calle"`, `"Via"`).
    let mut credited_street_prefix = false;
    if amr.start > 0 {
        let prev = amr.start - 1;
        if prev < 64
            && (sctx.clause_break_mask & (1u64 << prev)) == 0
            && ((ictx.verified_mask | sctx.unit_mask | extra_mask) & (1u64 << prev)) == 0
            && is_unambiguous_street_prefix(&sctx.tokens[prev])
        {
            extra_mask |= 1u64 << prev;
            credited_street_prefix = true;
        }
    }
    if let Some((_, prev_idx)) = try_hyphenated_zone_prefix(
        sctx.tokens,
        tok_idx,
        &eff_hn,
        ictx.verified_mask | sctx.unit_mask,
    ) {
        if prev_idx < 64 {
            extra_mask |= 1u64 << prev_idx;
        }
    }
    let display_hn = range_opt
        .map(|(r, _, _)| r)
        .unwrap_or(eff_hn);
    Some(HnSpanPlan {
        hn_cands,
        display_hn,
        extra_mask,
        credited_street_prefix,
    })
}

fn score_street_segment_cluster(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    actx: &StreetAmrCtx<'_>,
    hn_plan: &HnSpanPlan,
    street_dir: Option<&'static str>,
    mut segs: Vec<&TxgEntity>,
) -> Option<TxgHit> {
    let has_real_anchor = ictx.anchor_rank > 0 || ictx.interp.amr_indices.len() > 1;
    let eff_anchor = has_real_anchor
        .then_some(ictx.anchor_center)
        .flatten()
        .or(sctx.focus_pt);
    if let Some((ala, alo)) = eff_anchor {
        segs.sort_by(|a, b| {
            haversine_meters(a.lat, a.lon, ala, alo)
                .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
        });
    }
    segs.truncate(16);

    let dir_adj = directional_concordance_adjust(actx.q_dir, street_dir);
    let mut full_mask = ictx.verified_mask | hn_plan.extra_mask;
    if actx.dir_outside && actx.q_dir.is_some() && actx.q_dir == street_dir {
        if actx.amr.start > 0 && (actx.amr.start - 1) < 64 {
            full_mask |= 1u64 << (actx.amr.start - 1);
        }
        let end = actx.amr.start + actx.amr.len;
        if end < sctx.tokens.len() && end < 64 && canonical_dir_str(&sctx.tokens[end]) == street_dir
        {
            full_mask |= 1u64 << end;
        }
    }

    let mut primary_segs: Vec<&TxgEntity> = Vec::with_capacity(segs.len());
    let mut linked_segs: Vec<&TxgEntity> = Vec::new();
    for &st in &segs {
        if !actx.group_has_primary || actx.is_primary_seg(st) {
            primary_segs.push(st);
        } else {
            linked_segs.push(st);
        }
    }
    let primary_addrs = collect_street_addrs(sctx, &primary_segs);
    let linked_addrs = collect_street_addrs(sctx, &linked_segs);

    let has_street_affix_context = actx.amr_has_suffix || hn_plan.credited_street_prefix;
    let conflicting_toks = collect_conflicting_tokens(sctx.tokens, full_mask, sctx.unit_mask);
    if conflicting_toks.iter().any(|t| is_bare_street_affix(t))
        && actx.group_has_macro_admin
        && !has_street_affix_context
    {
        return None;
    }
    let allow_snap_interp = conflicting_toks.is_empty() && sctx.query_postcodes.is_empty()
        || (conflicting_toks.is_empty() && actx.has_admin_amr);

    let mut raw_hit = if !primary_segs.is_empty() {
        resolve_house_pooled(
            &primary_segs,
            &hn_plan.hn_cands,
            &primary_addrs,
            sctx.query_postcodes,
            eff_anchor,
            ictx.fine_unit_center,
        )
    } else {
        None
    };
    if !matches!(
        raw_hit,
        Some(HouseHit::Parcel(_, _, _) | HouseHit::Rooftop(_, _))
    ) && !linked_addrs.is_empty()
    {
        let primary_has_interp = matches!(raw_hit, Some(HouseHit::Interpolated { .. }));
        let corridor = LinkedCorridor {
            primary_segs: &primary_segs,
            primary_addrs_len: primary_addrs.len(),
            primary_has_interp,
            linked_segs: &linked_segs,
            linked_addrs: &linked_addrs,
        };
        if let Some(linked_hit) = try_linked_corridor_override(sctx, ictx, &corridor, &hn_plan.hn_cands)
        {
            raw_hit = Some(linked_hit);
        }
    }

    let is_exact_parcel_or_roof = matches!(
        raw_hit,
        Some(HouseHit::Parcel(_, _, _) | HouseHit::Rooftop(_, _))
    );
    let is_bracket_interp = matches!(
        raw_hit,
        Some(HouseHit::Interpolated {
            is_single_anchor: false,
            ..
        })
    );
    if primary_segs.is_empty() && !is_exact_parcel_or_roof && !is_bracket_interp {
        return None;
    }
    if !conflicting_toks.is_empty()
        && actx.group_has_macro_admin
        && !has_street_affix_context
        && !is_exact_parcel_or_roof
        && !(is_bracket_interp && actx.has_admin_amr)
    {
        return None;
    }

    let winning_street_hid = match &raw_hit {
        Some(HouseHit::Parcel(a, _, _) | HouseHit::RangedParcel(a) | HouseHit::Rooftop(a, _)) => {
            Some(a.street_hilbert_id)
        }
        _ => None,
    };
    let is_single_anchor_interp = matches!(
        raw_hit,
        Some(HouseHit::Interpolated {
            is_single_anchor: true,
            ..
        })
    );
    let active_segs = if primary_segs.is_empty() {
        &segs[..]
    } else {
        &primary_segs[..]
    };
    let mut hit = unpack_house_hit(
        raw_hit,
        active_segs,
        eff_anchor,
        ictx.fine_unit_center,
        false,
        allow_snap_interp,
    );
    if matches!(hit.match_level, "street" | "interpolated")
        && !sctx.focus_pois.is_empty()
        && !conflicting_toks.is_empty()
    {
        let max_from_hit =
            if hit.match_level == "interpolated" && !hit.is_street_snap && !is_single_anchor_interp {
                Some((hit.lat, hit.lon, 1_200.0))
            } else {
                None
            };
        if let Some((pla, plo)) = snap_street_to_colocated_poi(
            sctx,
            active_segs,
            &conflicting_toks,
            true,
            ictx.anchor_center,
            max_from_hit,
        ) {
            hit.lat = pla;
            hit.lon = plo;
        }
    }

    let primary_st = winning_street_hid
        .and_then(|whid| active_segs.iter().copied().find(|e| e.hilbert_id == whid))
        .unwrap_or_else(|| nearest_entity(active_segs, hit.lat, hit.lon));

    let mut comps = resolve_txg_admin_for_entity(
        sctx.macros,
        sctx.locals,
        hit.lat,
        hit.lon,
        primary_st.parent_admins,
        hit.locality_override,
    );
    if hit.postcode.is_some() {
        comps.postcode = hit.postcode.clone();
    }

    // Locality containment guard: re-resolve strictly inside the matched town if a pooled hit
    // landed > 300 m away in a different locality.
    let mut resolved = ResolvedStreetHit {
        hit,
        primary_st,
        comps,
    };
    let out_of_locality_mismatch = refine_out_of_locality_hit(
        sctx,
        ictx,
        active_segs,
        &hn_plan.hn_cands,
        allow_snap_interp,
        &mut resolved,
    );

    let st_subloc = sublocality_name(sctx.macros, resolved.primary_st);
    let admin_agree = admin_agreement_bonus_with_sub(ictx.all_matched_ents, &resolved.comps, st_subloc);
    let cur_loc_idx = if resolved.hit.locality_override != NO_ADMIN {
        resolved.hit.locality_override
    } else {
        resolved.primary_st.parent_admins[3]
    };
    enrich_components_from_matched(
        &mut resolved.comps,
        ictx.all_matched_ents,
        sctx.si,
        sctx.macros,
        sctx.macro_poly_by_idx,
        cur_loc_idx,
        (resolved.hit.lat, resolved.hit.lon),
    );

    let (pc_adj, matched_near_pc, exact_rooftop_pc, eff_full_mask, eff_dropped_zip_pen, eff_conflicting_toks) =
        adjust_street_postcode_score(
            sctx,
            ictx,
            &mut resolved,
            StreetPostcodeCtx {
                has_admin_amr: actx.has_admin_amr,
                admin_agree,
                full_mask,
            },
            conflicting_toks,
        );

    // Ungrounded fictional-city guard (runs after postcode clearance so a postcode-grounded
    // interpolated hit is never falsely downgraded to `"street"`).
    if resolved.hit.match_level == "interpolated"
        && !eff_conflicting_toks.is_empty()
        && (!actx.has_admin_amr || admin_agree == 0.0)
        && !matched_near_pc
        && !exact_rooftop_pc
        && pc_adj <= 0.0
    {
        resolved.hit.match_level = "street";
        resolved.hit.layer = "street";
        resolved.hit.precision_boost = 0.2;
    }

    let ResolvedStreetHit {
        hit,
        primary_st,
        mut comps,
    } = resolved;

    let fine_unit_adj = fine_unit_proximity_adjust(ictx.fine_unit_center, hit.lat, hit.lon);
    let out_of_locality_pen = if out_of_locality_mismatch
        && (pc_adj < 0.0
            || (matches!(hit.match_level, "interpolated" | "street")
                && ictx.anchor_center.is_some_and(|(ala, alo)| {
                    haversine_meters(ala, alo, hit.lat, hit.lon) > 2_500.0
                })))
    {
        1.7
    } else {
        0.0
    };
    let anchor_bonus = if has_real_anchor {
        anchor_proximity_bonus(ictx.anchor_center, hit.lat, hit.lon, 1.8, 2.5) - out_of_locality_pen
    } else {
        -out_of_locality_pen
    };

    let (out_layer, out_match_level) = hit.reported_precision();
    let is_out_street = out_match_level == "street";

    comps.housenumber = (!is_out_street).then(|| hn_plan.display_hn.clone());
    comps.street = Some(primary_st.name.clone());
    comps.unit = sctx.unit_display.map(str::to_string);

    let is_street_downgrade = hit.match_level == "street";
    let sub_country_ents: Vec<&TxgEntity> = ictx
        .all_matched_ents
        .iter()
        .copied()
        .filter(|e| matches!(e.layer, LAYER_REGION..=LAYER_MACROHOOD | LAYER_POSTALCODE))
        .collect();
    let sub_country_agree = admin_agreement_bonus(&sub_country_ents, &comps);
    let grounded_street = sub_country_agree > 0.0 || matched_near_pc;
    let eff_cov_mask = if is_street_downgrade {
        ictx.verified_mask
    } else {
        eff_full_mask
    };
    let eff_precision_boost = if is_street_downgrade {
        if !eff_conflicting_toks.is_empty() && !grounded_street {
            if pc_adj > 0.0 {
                0.4
            } else if eff_cov_mask.count_ones() >= 3 {
                -0.1
            } else {
                -1.2
            }
        } else if grounded_street && pc_adj >= 0.0 {
            1.1
        } else if grounded_street {
            0.7
        } else {
            hit.precision_boost
        }
    } else {
        hit.precision_boost
    };
    let coverage =
        (eff_cov_mask.count_ones() as f64).min(sctx.meaningful_count) / sctx.meaningful_count;
    let name = if is_out_street {
        primary_st.name.clone()
    } else {
        format!("{} {}", hn_plan.display_hn, primary_st.name)
    };
    let label = format_address_label(&name, &comps);
    let primary_name_bonus = if actx.is_primary_seg(primary_st) {
        0.55
    } else {
        0.0
    };
    let mut score_inputs = ScoreInputs {
        coverage,
        idf_sum: ictx.verified_idf,
        compactness: ictx.compactness,
        entity_prior: if is_street_downgrade && grounded_street {
            (primary_st.popularity() * 0.45 + primary_name_bonus).max(1.2)
        } else {
            primary_st.popularity() * 0.45 + primary_name_bonus
        },
        precision_boost: eff_precision_boost,
        admin_agree,
        anchor_bonus,
        postcode_adj: pc_adj,
        fine_unit_adj: if is_street_downgrade && !eff_conflicting_toks.is_empty() {
            fine_unit_adj.min(0.4)
        } else {
            fine_unit_adj
        },
        dir_adj,
        avg_text_score: ictx.avg_text_score,
        min_text_score: ictx.min_text_score,
        exact_amr_ratio: ictx.exact_amr_ratio,
        focus_bias: focus_proximity_bias(sctx.focus_pt, hit.lat, hit.lon),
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
        num_amrs: ictx.interp.amr_indices.len(),
        has_unmapped_hn: is_street_downgrade,
        ..ScoreInputs::default()
    };
    let (score, mut confidence, rank_features) = score_candidate_with_features(&score_inputs);
    if is_out_street && !is_street_downgrade && !primary_addrs.is_empty() {
        // Penalize coordinates when the known address range contradicts the number.
        // Missing coverage alone says nothing about the street's location. Both
        // cases still report street precision and omit the unverified number.
        score_inputs.match_level = "street";
        score_inputs.has_unmapped_hn = true;
        score_inputs.specificity = if grounded_street { 0.84 } else { 0.72 };
        let (_, street_conf, _) = score_candidate_with_features(&score_inputs);
        confidence = confidence.min(street_conf);
    }

    let mut matched_tokens = ictx.matched_toks.to_vec();
    let comps_pc_exact = comps.postcode.as_deref().is_some_and(|pc| {
        postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Exact
    });
    if eff_full_mask != full_mask || exact_rooftop_pc || comps_pc_exact {
        if let Some(ref pc) = comps.postcode {
            let pc_norm = normalize_attribute(pc);
            if !pc_norm.is_empty() && !matched_tokens.iter().any(|t| t == &pc_norm) {
                matched_tokens.push(pc_norm);
            }
        }
    }
    Some(TxgHit {
        label,
        name,
        lat: hit.lat,
        lon: hit.lon,
        layer: out_layer.to_string(),
        match_level: out_match_level.to_string(),
        confidence,
        score,
        shard_id: sctx.shard_id.to_string(),
        housenumber: (!is_out_street).then(|| hn_plan.display_hn.clone()),
        unit: sctx.unit_display.map(str::to_string),
        apn: hit.apn,
        postcode: comps.postcode.clone(),
        matched_tokens,
        conflicting_tokens: eff_conflicting_toks,
        components: Some(comps),
        rank_features,
        ..TxgHit::default()
    })
}

/// 1. Resolve pooled rooftops, parcels, and interpolations across street AMR groups.
pub(super) fn emit_street_address_candidates(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    candidates: &mut Vec<TxgHit>,
) -> bool {
    let mut emitted = false;
    let has_admin_amr = ictx
        .all_matched_ents
        .iter()
        .any(|e| is_container_layer(e.layer));

    for (&amr_idx, group) in ictx
        .interp
        .amr_indices
        .iter()
        .zip(ictx.entities_per_amr.iter())
    {
        let amr = &sctx.amrs[amr_idx];
        let (q_dir, dir_outside) = extract_query_directional(sctx.tokens, amr.start, amr.len);

        // Group street entities attached to this `ATTR` by directional (`None`/`N`/`S`/`E`/`W`).
        let mut buckets: BTreeMap<Option<&'static str>, Vec<&TxgEntity>> = BTreeMap::new();
        for &e in group {
            if e.layer == LAYER_STREET {
                let dir = extract_street_directional(&normalize_attribute(&e.name));
                buckets.entry(dir).or_default().push(e);
            }
        }
        if buckets.is_empty() {
            continue;
        }

        let amr_norm = amr.row.norm.as_str();
        let mut actx = StreetAmrCtx {
            amr,
            amr_norm,
            amr_has_suffix: attr_has_street_suffix(amr_norm),
            amr_strip_dir: strip_directional_affix(amr_norm),
            amr_decomp: decompound_street_variants(amr_norm),
            q_dir,
            dir_outside,
            group_has_primary: false,
            group_has_macro_admin: group.iter().any(|e| is_macro_admin_layer(e.layer)),
            has_admin_amr,
        };
        actx.group_has_primary = group
            .iter()
            .any(|st| st.layer == LAYER_STREET && actx.is_primary_seg(st));

        let has_leading_hn = ictx.unmapped_hns.iter().any(|(idx, lh)| {
            *idx < amr.start
                && is_house_number_adjacent_masked(
                    sctx.tokens,
                    *idx,
                    amr.start,
                    amr.len,
                    sctx.unit_mask,
                )
                && lh.len() <= 5
                && (*idx >= 64 || (sctx.query_zip_mask & (1u64 << *idx)) == 0)
        });

        let mut consumed_range_end_mask = 0u64;
        for (tok_idx, hn) in ictx.unmapped_hns {
            let Some(hn_plan) = build_hn_span_plan(
                sctx,
                ictx,
                amr,
                *tok_idx,
                hn,
                has_leading_hn,
                &mut consumed_range_end_mask,
            ) else {
                continue;
            };
            let hn_keys: Vec<u64> = hn_plan
                .hn_cands
                .iter()
                .map(|c| crate::codec::hn_sort_key(c))
                .collect();
            let cluster_hn_tier = |cluster: &[&TxgEntity]| -> u8 {
                let mut tier = 0u8;
                for e in cluster {
                    if let Some(addrs) = sctx.addr_by_street.get(&(sctx.si, e.hilbert_id)) {
                        tier = tier.max(1);
                        if addrs
                            .iter()
                            .any(|a| !a.is_range_anchor && hn_keys.contains(&a.hn_key))
                        {
                            return 2;
                        }
                    }
                }
                tier
            };
            let has_real_anchor = ictx.anchor_rank > 0 || ictx.interp.amr_indices.len() > 1;
            let eff_anchor = has_real_anchor
                .then_some(ictx.anchor_center)
                .flatten()
                .or(sctx.focus_pt);
            for (&street_dir, raw_segs) in &buckets {
                // Spatially cluster same-named street segments (`<= 3.5 km` single-linkage).
                let mut clusters = cluster_street_segments(raw_segs.clone(), 3_500.0);
                clusters.sort_by(|ca, cb| {
                    cluster_hn_tier(cb).cmp(&cluster_hn_tier(ca)).then_with(|| {
                        if let Some((ala, alo)) = eff_anchor {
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
                for segs in clusters.into_iter().take(12) {
                    if let Some(hit) = score_street_segment_cluster(
                        sctx, ictx, &actx, &hn_plan, street_dir, segs,
                    ) {
                        candidates.push(hit);
                        emitted = true;
                    }
                }
            }
        }
    }
    emitted
}

/// 3. Emit locally rescued fuzzy street hits (pooled sibling segments + unified unpacker).
pub(super) fn emit_rescued_street_candidates(
    sctx: &ShardScoreCtx<'_>,
    rescued: &[RescuedStreet],
    candidates: &mut Vec<TxgHit>,
) {
    for rs in rescued {
        let segs = &rs.segs;
        let hn = &rs.hn;
        let sim = rs.sim;
        let rescue_anchor = rs.anchor;
        if segs.is_empty() {
            continue;
        }
        let seg_refs: Vec<&TxgEntity> = segs.iter().collect();
        let addrs = collect_street_addrs(sctx, &seg_refs);
        let is_no_hn_rescue = hn.is_empty();
        let mut hit = if is_no_hn_rescue {
            let (lat, lon) = snap_addrs_to_postcode(&addrs, sctx.query_postcodes)
                .unwrap_or_else(|| snap_street_to_anchor(&seg_refs, rescue_anchor, None));
            ResolvedHouse {
                lat,
                lon,
                is_street_snap: false,
                match_level: "street",
                layer: "street",
                apn: None,
                postcode: None,
                locality_override: NO_ADMIN,
                precision_boost: 0.75,
            }
        } else {
            let mut hn_cands = vec![hn.clone()];
            push_hn_stem_fallbacks(hn, &mut hn_cands);
            let rh = resolve_house_pooled(
                &seg_refs,
                &hn_cands,
                &addrs,
                sctx.query_postcodes,
                rescue_anchor,
                None,
            );
            unpack_house_hit(rh, &seg_refs, rescue_anchor, None, true, sim >= 0.88)
        };

        if matches!(hit.match_level, "street" | "interpolated")
            && !sctx.focus_pois.is_empty()
        {
            let rs_uncovered =
                collect_conflicting_tokens(sctx.tokens, rs.explained_mask, sctx.unit_mask);
            if !rs_uncovered.is_empty() {
                let max_from_hit = if hit.match_level == "interpolated"
                    && !hit.is_street_snap
                    && !is_no_hn_rescue
                {
                    Some((hit.lat, hit.lon, 1_200.0))
                } else {
                    None
                };
                if let Some((pla, plo)) = snap_street_to_colocated_poi(
                    sctx,
                    &seg_refs,
                    &rs_uncovered,
                    true,
                    rescue_anchor,
                    max_from_hit,
                ) {
                    hit.lat = pla;
                    hit.lon = plo;
                }
            }
        }

        let st = nearest_entity(&seg_refs, hit.lat, hit.lon);
        let mut comps = resolve_txg_admin_for_entity(
            sctx.macros,
            sctx.locals,
            hit.lat,
            hit.lon,
            st.parent_admins,
            hit.locality_override,
        );
        if hit.postcode.is_some() {
            comps.postcode = hit.postcode.clone();
        }
        let mut pc_adj = postcode_score_adjust(
            hit.postcode.as_deref(),
            comps.postcode.as_deref(),
            sctx.query_postcodes,
        );
        if hit.postcode.is_none()
            && pc_adj < 0.0
            && rescue_anchor.is_some_and(|(ala, alo)| {
                haversine_meters(ala, alo, hit.lat, hit.lon) <= 2_500.0
            })
        {
            pc_adj = 0.0;
        }
        if pc_adj < -1.0 {
            continue;
        }
        let d_rescue_m = rescue_anchor
            .map(|(ala, alo)| haversine_meters(ala, alo, hit.lat, hit.lon))
            .unwrap_or(0.0);
        if d_rescue_m > rs.max_anchor_dist_m {
            let exact_pc_rooftop = hit.is_exact_point() && pc_adj > 0.0;
            let city_only_megacity_rooftop = sctx.query_postcodes.is_empty()
                && hit.is_exact_point()
                && sim >= 0.92
                && d_rescue_m <= 18_000.0;
            if !exact_pc_rooftop && !city_only_megacity_rooftop {
                continue;
            }
        }
        if hit.match_level == "interpolated" && (sim < 0.85 || pc_adj < 0.0) {
            hit.match_level = "street";
            hit.layer = "street";
            hit.precision_boost = 0.2;
        }
        let (out_layer, out_match_level) = hit.reported_precision();
        let is_out_street = out_match_level == "street";
        let emit_hn = !is_no_hn_rescue && !is_out_street;
        comps.housenumber = emit_hn.then(|| hn.clone());
        comps.street = Some(st.name.clone());
        comps.unit = sctx.unit_display.map(str::to_string);
        let name = if emit_hn {
            format!("{hn} {}", st.name)
        } else {
            st.name.clone()
        };
        let label = format_address_label(&name, &comps);
        let anchor_b = anchor_proximity_bonus(rescue_anchor, hit.lat, hit.lon, 1.6, 2.5);
        let strong_rescue = (hit.is_exact_point() && (sim >= 0.96 || pc_adj >= 0.0))
            || (hit.match_level == "interpolated"
                && !hit.is_street_snap
                && sim >= 0.88
                && pc_adj >= 0.0)
            || (hit.match_level == "interpolated" && sim >= 0.96 && pc_adj >= 0.0);
        let exact_local_street = !strong_rescue
            && pc_adj >= 0.0
            && ((is_no_hn_rescue
                && (pc_adj > 0.0 || (d_rescue_m <= 2_500.0 && sim >= 0.95)))
                || (pc_adj > 0.0
                    && sim >= if rs.has_st_affix { 0.89 } else { 0.94 }
                    && rs.unexplained_nonstop <= if rs.has_st_affix { 5 } else { 3 })
                || (!is_no_hn_rescue
                    && d_rescue_m <= 2_500.0
                    && sim >= if rs.has_st_affix { 0.90 } else { 0.95 }
                    && rs.unexplained_nonstop <= if rs.has_st_affix { 4 } else { 2 })
                || (!is_no_hn_rescue && sim >= 0.95 && rs.unexplained_nonstop <= 1)
                || (!is_no_hn_rescue && sim >= 0.93 && rs.unexplained_nonstop == 0));

        let container_ents: Vec<&TxgEntity> = sctx
            .ent_map
            .values()
            .filter(|e| {
                is_container_layer(e.layer)
                    && rs
                        .container_norms
                        .iter()
                        .any(|cn| cn == &normalize_attribute(&e.name))
            })
            .collect();
        let rescued_admin_agree = if strong_rescue || exact_local_street {
            admin_agreement_bonus(&container_ents, &comps).min(1.20)
        } else {
            0.0
        };
        let rescued_wrong_town_pen = if !hit.is_exact_point() && d_rescue_m > 2_500.0 {
            let queried_locs: Vec<String> = container_ents
                .iter()
                .filter(|e| matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD))
                .map(|e| normalize_attribute(&e.name))
                .filter(|s| !s.is_empty())
                .collect();
            let comp_loc = comps
                .locality
                .as_deref()
                .map(normalize_attribute)
                .unwrap_or_default();
            let agrees = !comp_loc.is_empty()
                && queried_locs.iter().any(|ql| {
                    comp_loc == *ql
                        || norm_contains_phrase(&comp_loc, ql)
                        || norm_contains_phrase(ql, &comp_loc)
                });
            if !queried_locs.is_empty() && !comp_loc.is_empty() && !agrees {
                1.5
            } else {
                0.0
            }
        } else {
            0.0
        };

        let mut score_inputs = ScoreInputs {
            coverage: if hit.match_level == "street" {
                if exact_local_street {
                    0.86 * rs.explained_ratio
                } else {
                    0.65 * rs.explained_ratio
                }
            } else {
                rs.explained_ratio
            },
            idf_sum: if strong_rescue {
                12.0 * sim * rs.explained_ratio
            } else if exact_local_street {
                6.5 * rs.explained_ratio
            } else {
                0.0
            },
            compactness: if strong_rescue {
                0.65
            } else if exact_local_street {
                0.50
            } else {
                0.0
            },
            entity_prior: sim * 3.0 - rescued_wrong_town_pen,
            precision_boost: if exact_local_street {
                hit.precision_boost.max(0.75)
            } else {
                hit.precision_boost
            },
            admin_agree: rescued_admin_agree,
            anchor_bonus: anchor_b,
            postcode_adj: pc_adj,
            avg_text_score: sim,
            min_text_score: sim,
            exact_amr_ratio: if strong_rescue && sim >= 0.96 && rs.unexplained_nonstop == 0 {
                1.0
            } else if exact_local_street {
                0.70
            } else if strong_rescue {
                0.70 * rs.explained_ratio
            } else {
                0.0
            },
            focus_bias: focus_proximity_bias(sctx.focus_pt, hit.lat, hit.lon),
            conflicting_count: rs.unexplained_nonstop
                + usize::from(hit.match_level == "street" && !exact_local_street),
            match_level: hit.match_level,
            specificity: if hit.match_level == "parcel" { 1.02 } else { 1.00 },
            popularity: st.popularity(),
            num_amrs: if strong_rescue || exact_local_street { 2 } else { 1 },
            is_rescued: true,
            ..ScoreInputs::default()
        };
        let (score, mut confidence, rank_features) = score_candidate_with_features(&score_inputs);
        // A fuzzy street rescue also weakens confidence in the location itself.
        if is_out_street && hit.match_level != "street" && (sim < 0.99 || !addrs.is_empty()) {
            score_inputs.match_level = "street";
            score_inputs.has_unmapped_hn = !is_no_hn_rescue;
            score_inputs.specificity = 0.84;
            let (_, street_conf, _) = score_candidate_with_features(&score_inputs);
            confidence = confidence.min(street_conf);
        }
        let mut rescued_matched = rs.container_norms.clone();
        let st_norm = normalize_attribute(&st.name);
        if !st_norm.is_empty() && !rescued_matched.contains(&st_norm) {
            rescued_matched.push(st_norm);
        }
        let rescued_conflicting =
            collect_conflicting_tokens(sctx.tokens, rs.explained_mask, sctx.unit_mask);
        candidates.push(TxgHit {
            label,
            name,
            lat: hit.lat,
            lon: hit.lon,
            layer: out_layer.to_string(),
            match_level: out_match_level.to_string(),
            confidence,
            score,
            shard_id: sctx.shard_id.to_string(),
            housenumber: emit_hn.then(|| hn.clone()),
            unit: sctx.unit_display.map(str::to_string),
            apn: hit.apn,
            postcode: comps.postcode.clone(),
            matched_tokens: rescued_matched,
            conflicting_tokens: rescued_conflicting,
            components: Some(comps),
            rank_features,
            ..TxgHit::default()
        });
    }
}

#[inline]
fn nearest_entity<'a>(segs: &[&'a TxgEntity], lat: f64, lon: f64) -> &'a TxgEntity {
    segs.iter()
        .copied()
        .min_by(|a, b| {
            let da = (a.lat - lat).powi(2) + (a.lon - lon).powi(2);
            let db = (b.lat - lat).powi(2) + (b.lon - lon).powi(2);
            da.total_cmp(&db)
        })
        .unwrap_or(segs[0])
}

fn collect_street_addrs<'a>(sctx: &ShardScoreCtx<'a>, segs: &[&TxgEntity]) -> Vec<&'a TxgAddr> {
    let mut out = Vec::new();
    for st in segs {
        if let Some(list) = sctx.addr_by_street.get(&(sctx.si, st.hilbert_id)) {
            out.extend(list.iter());
        }
    }
    out
}

struct LinkedCorridor<'a, 'b> {
    primary_segs: &'b [&'b TxgEntity],
    primary_addrs_len: usize,
    primary_has_interp: bool,
    linked_segs: &'b [&'b TxgEntity],
    linked_addrs: &'b [&'a TxgAddr],
}

struct ResolvedStreetHit<'a> {
    hit: ResolvedHouse,
    primary_st: &'a TxgEntity,
    comps: TxgComponents,
}

struct StreetPostcodeCtx {
    has_admin_amr: bool,
    admin_agree: f64,
    full_mask: u64,
}

/// Consult pack-time collinear/suffix-linked entities when primary segments lack an exact rooftop.
fn try_linked_corridor_override<'a>(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    corridor: &LinkedCorridor<'a, '_>,
    hn_cands: &[String],
) -> Option<HouseHit<'a>> {
    let LinkedCorridor {
        primary_segs,
        primary_addrs_len,
        primary_has_interp,
        linked_segs,
        linked_addrs,
    } = *corridor;
    let query_postcodes = sctx.query_postcodes;
    let linked_hit = resolve_house_pooled(
        linked_segs,
        hn_cands,
        linked_addrs,
        query_postcodes,
        ictx.anchor_center,
        ictx.fine_unit_center,
    )?;
    let (lla, llo, lpc, is_exact_linked) = match &linked_hit {
        HouseHit::Parcel(a, _, ipc) => (
            a.lat,
            a.lon,
            if a.postcode.is_empty() {
                ipc.unwrap_or("")
            } else {
                a.postcode.as_str()
            },
            true,
        ),
        HouseHit::Rooftop(a, _) => (a.lat, a.lon, a.postcode.as_str(), true),
        HouseHit::Interpolated {
            lat,
            lon,
            postcode,
            ..
        } if primary_addrs_len < 3 && !primary_has_interp => {
            (*lat, *lon, postcode.as_deref().unwrap_or(""), false)
        }
        _ => return None,
    };
    let pc_conc = postcode_concordance(lpc, query_postcodes);
    if pc_conc == PostcodeConcordance::Conflict {
        return None;
    }
    let allow_linked = primary_addrs_len < 3
        || (is_exact_linked
            && !primary_has_interp
            && (pc_conc == PostcodeConcordance::Exact || query_postcodes.is_empty()));
    if !allow_linked {
        return None;
    }
    let on_primary_corridor = primary_segs.is_empty()
        || primary_segs.iter().any(|p| {
            let max_d = if p.polyline.is_empty() { 150.0 } else { 75.0 };
            entity_closest_point_and_dist_m(lla, llo, p).2 <= max_d
        });
    on_primary_corridor.then_some(linked_hit)
}

/// Re-resolve strictly among local segments/addresses if a pooled hit landed > 300 m away in a
/// different locality than the matched town. Returns `true` if a > 1.2 km mismatch still persists.
fn refine_out_of_locality_hit<'a>(
    sctx: &ShardScoreCtx<'a>,
    ictx: &InterpScoreCtx<'a>,
    segs: &[&'a TxgEntity],
    hn_cands: &[String],
    allow_snap_interp: bool,
    resolved: &mut ResolvedStreetHit<'a>,
) -> bool {
    let hit = &mut resolved.hit;
    let primary_st = &mut resolved.primary_st;
    let comps = &mut resolved.comps;
    let Some((ala, alo)) = ictx.anchor_center else {
        return false;
    };
    if haversine_meters(ala, alo, hit.lat, hit.lon) <= 300.0 || comps.locality.is_none() {
        return false;
    }
    let matched_locs: Vec<String> = ictx
        .all_matched_ents
        .iter()
        .filter(|e| matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD))
        .map(|e| normalize_attribute(&e.name))
        .filter(|s| !s.is_empty())
        .collect();
    if matched_locs.is_empty() {
        return false;
    }
    let agrees_loc = |c: &TxgComponents| -> bool {
        let hl = c.locality.as_deref().map(normalize_attribute).unwrap_or_default();
        let hb = c
            .neighbourhood
            .as_deref()
            .map(normalize_attribute)
            .unwrap_or_default();
        matched_locs
            .iter()
            .any(|ml| (!hl.is_empty() && ml == &hl) || (!hb.is_empty() && ml == &hb))
    };
    if agrees_loc(comps) {
        return false;
    }

    let loc_idx_matches = |idx: u32| -> bool {
        idx != NO_ADMIN
            && sctx.macros.get(idx as usize).is_some_and(|m| {
                let mn = normalize_attribute(&m.name);
                matched_locs.iter().any(|ml| ml == &mn)
            })
    };
    let local_segs: Vec<&TxgEntity> = segs
        .iter()
        .copied()
        .filter(|st| loc_idx_matches(st.parent_admins[3]) || loc_idx_matches(st.parent_admins[4]))
        .collect();
    let mut local_addrs: Vec<&TxgAddr> = Vec::new();
    for st in segs {
        let st_ok = loc_idx_matches(st.parent_admins[3]) || loc_idx_matches(st.parent_admins[4]);
        if let Some(list) = sctx.addr_by_street.get(&(sctx.si, st.hilbert_id)) {
            for a in list {
                let eff_loc = if a.locality_override != NO_ADMIN {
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
            segs
        } else {
            &local_segs[..]
        };
        let alt = unpack_house_hit(
            resolve_house_pooled(
                use_segs,
                hn_cands,
                &local_addrs,
                sctx.query_postcodes,
                ictx.anchor_center,
                ictx.fine_unit_center,
            ),
            use_segs,
            ictx.anchor_center,
            ictx.fine_unit_center,
            false,
            allow_snap_interp,
        );
        let alt_st = nearest_entity(use_segs, alt.lat, alt.lon);
        let mut alt_comps = resolve_txg_admin_for_entity(
            sctx.macros,
            sctx.locals,
            alt.lat,
            alt.lon,
            alt_st.parent_admins,
            alt.locality_override,
        );
        if alt.postcode.is_some() {
            alt_comps.postcode = alt.postcode.clone();
        }
        let d_hit = haversine_meters(ala, alo, hit.lat, hit.lon);
        let d_alt = haversine_meters(ala, alo, alt.lat, alt.lon);
        let preserve_exact_rooftop = hit.is_exact_point()
            && !alt.is_exact_point()
            && hit.postcode.as_deref().is_some_and(|pc| {
                postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Exact
            })
            && (d_alt > 2_500.0 || haversine_meters(hit.lat, hit.lon, alt.lat, alt.lon) <= 250.0);
        if !preserve_exact_rooftop
            && agrees_loc(&alt_comps)
            && d_alt <= 12_000.0
            && (d_alt <= 2_500.0 || d_alt < d_hit)
        {
            *hit = alt;
            *primary_st = alt_st;
            *comps = alt_comps;
        }
    }
    comps.locality.is_some()
        && !agrees_loc(comps)
        && haversine_meters(ala, alo, hit.lat, hit.lon) > 1_200.0
}

/// Apply Voronoi-postcode clearance, shard-wide postcode footprint guards, and rooftop postcode recovery.
fn adjust_street_postcode_score(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    resolved: &mut ResolvedStreetHit<'_>,
    pctx: StreetPostcodeCtx,
    conflicting_toks: Vec<String>,
) -> (f64, bool, bool, u64, f64, Vec<String>) {
    let hit = &mut resolved.hit;
    let comps = &mut resolved.comps;
    let StreetPostcodeCtx {
        has_admin_amr,
        admin_agree,
        full_mask,
    } = pctx;
    let mut pc_adj = postcode_score_adjust(
        hit.postcode.as_deref(),
        comps.postcode.as_deref(),
        sctx.query_postcodes,
    );
    let orig_comps_pc_exact = comps.postcode.as_deref().is_some_and(|pc| {
        postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Exact
    });
    let mut matched_near_pc = false;
    if hit.postcode.is_none() && !hit.is_exact_point() && !sctx.query_postcodes.is_empty() {
        let nearest_exact_pc = ictx
            .all_matched_ents
            .iter()
            .filter(|e| {
                e.layer == LAYER_POSTALCODE
                    && postcode_concordance(&e.name, sctx.query_postcodes)
                        == PostcodeConcordance::Exact
            })
            .map(|e| (haversine_meters(hit.lat, hit.lon, e.lat, e.lon), e))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((pc_d, pc_ent)) = nearest_exact_pc {
            let pc_area_sr = ictx
                .interp
                .amr_indices
                .iter()
                .map(|&ai| &sctx.amrs[ai])
                .filter(|a| {
                    postcode_concordance(&a.row.norm, sctx.query_postcodes)
                        == PostcodeConcordance::Exact
                })
                .map(|a| a.row.footprint.area_steradians())
                .fold(0.0f64, f64::max);
            let max_pc_d = postcode_effective_radius_m(pc_area_sr, pc_ent.popularity());
            let near_pc_d = (max_pc_d * 0.75).max(6_000.0);
            if pc_d <= 2_500.0 {
                matched_near_pc = true;
                if pc_adj < 0.0 {
                    pc_adj = 0.0;
                }
                comps.postcode = Some(pc_ent.name.clone());
            } else if pc_d <= near_pc_d && pc_adj >= 0.0 {
                matched_near_pc = true;
                if comps.postcode.is_none() {
                    comps.postcode = Some(pc_ent.name.clone());
                }
            } else if pc_d > max_pc_d {
                if hit.is_street_snap && hit.match_level == "interpolated" {
                    hit.match_level = "street";
                    hit.layer = "street";
                    hit.precision_boost = 0.2;
                }
                if pc_adj >= 0.0 {
                    pc_adj = -1.2;
                }
            }
        }
    }
    if pc_adj < 0.0 && (!has_admin_amr || admin_agree == 0.0) {
        pc_adj -= 2.4;
    }
    if hit.match_level == "interpolated" && pc_adj < 0.0 && pc_adj > -1.0 {
        pc_adj = -0.9;
    }

    let exact_rooftop_pc = hit.postcode.as_deref().is_some_and(|pc| {
        postcode_concordance(pc, sctx.query_postcodes) == PostcodeConcordance::Exact
    }) || ((hit.is_exact_point() || admin_agree > 0.0) && orig_comps_pc_exact);
    let (eff_full_mask, mut eff_dropped_zip_pen, eff_conflicting_toks) =
        if exact_rooftop_pc && sctx.query_zip_mask != 0 && (full_mask & sctx.query_zip_mask) == 0 {
            let m = full_mask | sctx.query_zip_mask;
            (m, 0.0, collect_conflicting_tokens(sctx.tokens, m, sctx.unit_mask))
        } else {
            (full_mask, ictx.dropped_zip_penalty, conflicting_toks)
        };

    if sctx.query_zip_mask != 0
        && (eff_full_mask & sctx.query_zip_mask) == 0
        && !exact_rooftop_pc
        && !sctx.shard_exact_pc_pts.is_empty()
    {
        let mut outside_all = true;
        let mut min_pc_d = f64::INFINITY;
        for &(pla, plo, rad_m) in sctx.shard_exact_pc_pts {
            let d = haversine_meters(hit.lat, hit.lon, pla, plo);
            if d <= rad_m {
                outside_all = false;
                break;
            }
            if d < min_pc_d {
                min_pc_d = d;
            }
        }
        if outside_all {
            let pen = if min_pc_d > 20_000.0 { 4.5 } else { 2.8 };
            eff_dropped_zip_pen = eff_dropped_zip_pen.max(pen);
        }
    }

    let same_prefix_limit_m = if hit.is_exact_point() && admin_agree > 0.0 {
        8_500.0
    } else {
        5_000.0
    };
    let far_same_prefix = ictx.anchor_center.is_none_or(|(ala, alo)| {
        haversine_meters(ala, alo, hit.lat, hit.lon) > same_prefix_limit_m
    });
    if sctx.query_zip_mask != 0
        && (eff_full_mask & sctx.query_zip_mask) == 0
        && pc_adj < 0.0
        && pc_adj > -1.0
        && (!hit.is_exact_point() || far_same_prefix)
    {
        pc_adj = -1.6;
    }

    (
        pc_adj,
        matched_near_pc,
        exact_rooftop_pc,
        eff_full_mask,
        eff_dropped_zip_pen,
        eff_conflicting_toks,
    )
}

fn collect_txg_street_intersections<'a>(
    si: usize,
    group_a: &[&'a TxgEntity],
    group_b: &[&'a TxgEntity],
    addr_by_street: &HashMap<(usize, u32), Vec<TxgAddr>>,
    out: &mut Vec<(&'a TxgEntity, &'a TxgEntity, f64, f64, f64)>,
) {
    for &ea in group_a {
        let na = normalize_attribute(&ea.name);
        let addrs_a = addr_by_street.get(&(si, ea.hilbert_id));
        for &eb in group_b {
            if ea.hilbert_id == eb.hilbert_id || na == normalize_attribute(&eb.name) {
                continue;
            }
            if haversine_meters(ea.lat, ea.lon, eb.lat, eb.lon) > 30_000.0 {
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
            // 2. Rooftop address-cloud corner matching + rooftop-vs-polyline cross-checks.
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
                if best.is_none_or(|b| b.2 > 20.0) {
                    check_addrs_against_polyline(addrs_a, eb, &mut best);
                    check_addrs_against_polyline(addrs_b, ea, &mut best);
                }
            }
            if best.is_none() {
                let d_cent = haversine_meters(ea.lat, ea.lon, eb.lat, eb.lon);
                if d_cent <= 180.0 {
                    best = Some(((ea.lat + eb.lat) * 0.5, (ea.lon + eb.lon) * 0.5, d_cent));
                }
            }
            if let Some((la, lo, d)) = best {
                if d <= 220.0 {
                    out.push((ea, eb, la, lo, d));
                }
            }
        }
    }
}

fn check_addrs_against_polyline(
    addrs: Option<&Vec<TxgAddr>>,
    other: &TxgEntity,
    best: &mut Option<(f64, f64, f64)>,
) {
    let Some(list) = addrs else {
        return;
    };
    let step = (list.len() / 200).max(1);
    for seg in other.polyline_segments() {
        if seg.len() < 2 {
            continue;
        }
        for a in list.iter().step_by(step) {
            for w in seg.windows(2) {
                let (pla, plo, d) = project_point_to_seg((a.lat, a.lon), w[0], w[1]);
                if best.is_none_or(|cur| d < cur.2) {
                    *best = Some(((a.lat + pla) * 0.5, (a.lon + plo) * 0.5, d));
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
