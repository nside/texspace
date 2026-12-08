//! Local focus-scoped fuzzy street rescue (`find_rescued_streets`) for messy/typo'd addresses.

use std::collections::HashMap;

use strsim::jaro_winkler;
use texspace_spatial::{Footprint, haversine_meters};
use texspace_text::query_parse::*;
use texspace_text::{
    double_metaphone, has_non_latin_script, is_bare_street_affix, normalize_attribute,
    romanize_to_latin_variants,
};

use super::helpers::verified_interp_mask;
use super::house::{
    Interp, MatchedAmr, ShardInterpPlan, compute_interp_anchor, postcode_effective_radius_m,
};
use super::types::*;
use crate::format::TxgEntity;

#[derive(Clone)]
pub(super) struct RescuedStreet {
    pub segs: Vec<TxgEntity>,
    pub hn: String,
    pub sim: f64,
    pub anchor: Option<(f64, f64)>,
    pub max_anchor_dist_m: f64,
    pub unexplained_nonstop: usize,
    pub explained_ratio: f64,
    pub explained_mask: u64,
    pub has_st_affix: bool,
    pub container_norms: Vec<String>,
}

#[derive(Clone, Copy)]
pub(super) struct RescueQuery<'a> {
    pub tokens: &'a [String],
    pub unit_mask: u64,
    pub clause_break_mask: u64,
    pub global_query_zip_mask: u64,
}

#[derive(Clone, Copy)]
struct RescueScore {
    sim: f64,
    unexplained_nonstop: usize,
    explained_ratio: f64,
    explained_mask: u64,
    has_st_affix: bool,
}

struct RescueBucket {
    score: RescueScore,
    segs: Vec<TxgEntity>,
}

#[derive(Clone, Copy)]
struct RescueAnchorCtx {
    blocked: u64,
    total_nonstop: usize,
    top_has_matched_zip: bool,
    top_anchor_pt: (f64, f64),
    max_anchor_km: f64,
}

type RescueByName = HashMap<(String, String), RescueBucket>;

#[inline]
fn has_alpha_word(v: &[String]) -> bool {
    v.iter()
        .any(|t| t.len() >= 3 && t.chars().any(|c| c.is_alphabetic()))
}

#[inline]
fn has_street_affix_tok(v: &[String]) -> bool {
    v.iter()
        .any(|t| is_bare_street_affix(t) || attr_has_street_suffix(t))
}

#[inline]
fn slice_mask(sl: &[(String, usize)]) -> u64 {
    let mut m = 0u64;
    for &(_, idx) in sl {
        if idx < 64 {
            m |= 1u64 << idx;
        }
    }
    m
}

type RescueContainer<'a> = (&'a Interp, &'a [Vec<u32>], u64, (f64, f64));

fn select_rescue_container<'a>(
    plan: &'a ShardInterpPlan,
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
    global_query_zip_mask: u64,
    require_zip: bool,
) -> Option<RescueContainer<'a>> {
    let mut best: Option<RescueContainer<'a>> = None;
    for (interp, per_amr) in &plan.interp_entities {
        let verified_mask = verified_interp_mask(interp, per_amr, amrs, true);
        if verified_mask == 0 {
            continue;
        }
        if require_zip
            && global_query_zip_mask != 0
            && (verified_mask & global_query_zip_mask) == 0
        {
            continue;
        }
        if !require_zip && global_query_zip_mask != 0 && interp.focus_area_sr >= 2.5e-3 {
            continue;
        }
        if !require_zip && global_query_zip_mask == 0 && interp.focus_area_sr >= 2.5e-2 {
            continue;
        }
        let has_admin_container = per_amr.iter().any(|hids| {
            hids.iter().any(|hid| {
                ent_map.get(hid).is_some_and(|e| {
                    is_admin_or_subadmin_layer(e.layer) || e.layer == LAYER_POSTALCODE
                })
            })
        });
        if !has_admin_container {
            continue;
        }
        let loc_anchor = interp
            .amr_indices
            .iter()
            .zip(per_amr.iter())
            .filter(|&(&ai, _)| {
                let row = &amrs[ai].row;
                !row.norm.bytes().all(|b| b.is_ascii_digit())
                    && !attr_has_street_suffix(&row.norm)
                    && row.footprint.area_steradians() < 1.5e-3
            })
            .flat_map(|(&ai, hids)| {
                let area = amrs[ai].row.footprint.area_steradians();
                hids.iter().filter_map(move |hid| {
                    ent_map
                        .get(hid)
                        .filter(|e| {
                            matches!(
                                e.layer,
                                LAYER_LOCALITY | LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD
                            )
                        })
                        .map(|e| (area, (e.lat, e.lon)))
                })
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, pt)| pt);
        let (anchor_opt, _, _) = compute_interp_anchor(interp, per_amr, amrs, ent_map, true);
        let Some(anchor) = anchor_opt.or(loc_anchor) else {
            continue;
        };
        let better = best.is_none_or(|(prev, _, prev_vm, _)| {
            verified_mask.count_ones() > prev_vm.count_ones()
                || (verified_mask.count_ones() == prev_vm.count_ones()
                    && interp.focus_area_sr < prev.focus_area_sr)
        });
        if better {
            best = Some((interp, per_amr.as_slice(), verified_mask, anchor));
        }
    }
    best
}

fn upsert_rescue_entry(
    by_name: &mut RescueByName,
    key: (String, String),
    score: RescueScore,
    st: &TxgEntity,
) {
    let entry = by_name.entry(key).or_insert_with(|| RescueBucket {
        score,
        segs: Vec::new(),
    });
    if score.sim > entry.score.sim
        || ((score.sim - entry.score.sim).abs() < 1e-6
            && score.unexplained_nonstop < entry.score.unexplained_nonstop)
    {
        entry.score = score;
    }
    if !entry.segs.iter().any(|x| x.hilbert_id == st.hilbert_id) {
        entry.segs.push(st.clone());
    }
}

fn run_no_hn_street_postcode_rescue(
    q: &RescueQuery<'_>,
    anchor: &RescueAnchorCtx,
    rescue_candidates: &[TxgEntity],
    by_name: &mut RescueByName,
) {
    let tokens = q.tokens;
    let clause_break_mask = q.clause_break_mask;
    let RescueAnchorCtx {
        blocked,
        total_nonstop,
        top_has_matched_zip,
        top_anchor_pt,
        max_anchor_km,
    } = *anchor;
    let mut raw_clauses: Vec<Vec<(String, usize)>> = Vec::new();
    let mut cur: Vec<(String, usize)> = Vec::new();
    let push_clause = |raw: &mut Vec<Vec<(String, usize)>>, c: &mut Vec<(String, usize)>| {
        let strs: Vec<String> = c.iter().map(|(s, _)| s.clone()).collect();
        if has_alpha_word(&strs) && has_street_affix_tok(&strs) {
            raw.push(std::mem::take(c));
        } else {
            c.clear();
        }
    };
    for (i, t) in tokens.iter().enumerate() {
        let is_blk = i < 64 && (blocked & (1u64 << i)) != 0;
        if is_blk || is_zip_plus4_extension(tokens, i) {
            push_clause(&mut raw_clauses, &mut cur);
            continue;
        }
        cur.push((t.clone(), i));
        if i < 64 && (clause_break_mask & (1u64 << i)) != 0 {
            push_clause(&mut raw_clauses, &mut cur);
        }
    }
    push_clause(&mut raw_clauses, &mut cur);

    let mut clauses: Vec<(Vec<String>, u64)> = Vec::new();
    let mut add_slice = |sl: &[(String, usize)]| {
        let v: Vec<String> = sl.iter().map(|(s, _)| s.clone()).collect();
        if has_alpha_word(&v) && has_street_affix_tok(&v) && !clauses.iter().any(|(ex, _)| ex == &v)
        {
            clauses.push((v, slice_mask(sl)));
        }
    };
    for rc in &raw_clauses {
        add_slice(rc);
        if rc.len() >= 3 {
            for k in 1..rc.len().saturating_sub(1) {
                if is_bare_street_affix(&rc[k].0) {
                    add_slice(&rc[k..]);
                    add_slice(&rc[..=k]);
                    break;
                }
            }
            if rc.last().is_some_and(|(l, _)| is_bare_street_affix(l)) {
                for take_n in [3usize, 2] {
                    if rc.len() > take_n {
                        add_slice(&rc[rc.len() - take_n..]);
                    }
                }
            }
        }
    }

    let no_hn_max_km = if top_has_matched_zip {
        max_anchor_km.clamp(6.0, 12.5)
    } else {
        6.0
    };
    let no_hn_min_eff = if top_has_matched_zip { 0.90 } else { 0.94 };
    for (street_toks, street_mask) in clauses {
        let explained_mask = blocked | street_mask;
        let unexplained_nonstop = tokens
            .iter()
            .enumerate()
            .filter(|&(i, t)| {
                i < 64
                    && (explained_mask & (1u64 << i)) == 0
                    && !is_zip_plus4_extension(tokens, i)
                    && !texspace_text::is_stopword(t)
            })
            .count();
        if unexplained_nonstop > 10 {
            continue;
        }
        let explained_ratio = ((total_nonstop.saturating_sub(unexplained_nonstop)) as f64
            / total_nonstop as f64)
            .clamp(0.40, 1.0);
        let q_dir = street_toks
            .first()
            .and_then(|t| canonical_dir_str(t))
            .or_else(|| street_toks.last().and_then(|t| canonical_dir_str(t)));
        let q_is_ascii = street_toks.iter().all(|t| t.is_ascii());
        for st in rescue_candidates {
            let d_km = haversine_meters(top_anchor_pt.0, top_anchor_pt.1, st.lat, st.lon) / 1000.0;
            if d_km > no_hn_max_km {
                continue;
            }
            let sn = normalize_attribute(&st.name);
            let mut eff = score_local_street_rescue(&street_toks, &sn, q_dir);
            if q_is_ascii && has_non_latin_script(&st.name) {
                for rom in romanize_to_latin_variants(&st.name) {
                    let r_eff = score_local_street_rescue(&street_toks, &rom, q_dir);
                    if r_eff > eff {
                        eff = r_eff;
                    }
                }
            }
            if eff >= no_hn_min_eff {
                let s = eff + 0.03 / (1.0 + d_km / 2.0);
                upsert_rescue_entry(
                    by_name,
                    (sn, String::new()),
                    RescueScore {
                        sim: s,
                        unexplained_nonstop,
                        explained_ratio,
                        explained_mask,
                        has_st_affix: true,
                    },
                    st,
                );
            }
        }
    }
}

fn push_trimmed_after(
    out: &mut Vec<(Vec<String>, u64)>,
    after_v: &[(String, usize)],
    top_has_matched_zip: bool,
) {
    let mut push_side = |sl: &[(String, usize)]| {
        let v: Vec<String> = sl.iter().map(|(s, _)| s.clone()).collect();
        if has_alpha_word(&v) && !out.iter().any(|(ex, _)| ex == &v) {
            out.push((v, slice_mask(sl)));
        }
    };
    let mut found_affix = false;
    for k in 1..after_v.len().saturating_sub(1) {
        if is_bare_street_affix(&after_v[k].0) {
            push_side(&after_v[..=k]);
            found_affix = true;
            break;
        }
    }
    if !found_affix && top_has_matched_zip && after_v.len() >= 2 {
        for take_n in [2usize, 1] {
            if after_v.len() > take_n && (take_n != 1 || after_v[0].0.chars().count() >= 5) {
                push_side(&after_v[..take_n]);
            }
        }
    }
}

fn push_trimmed_before(
    out: &mut Vec<(Vec<String>, u64)>,
    before_v: &[(String, usize)],
    top_has_matched_zip: bool,
) {
    if before_v.len() < 2 {
        return;
    }
    let mut push_side = |sl: &[(String, usize)]| {
        let v: Vec<String> = sl.iter().map(|(s, _)| s.clone()).collect();
        if has_alpha_word(&v) && !out.iter().any(|(ex, _)| ex == &v) {
            out.push((v, slice_mask(sl)));
        }
    };
    let mut found_affix = false;
    for k in 1..before_v.len().saturating_sub(1) {
        if is_bare_street_affix(&before_v[k].0) {
            push_side(&before_v[k..]);
            found_affix = true;
            break;
        }
    }
    if let Some((last, _)) = before_v.last() {
        if attr_has_street_suffix(last) && last.len() >= 6 {
            push_side(&before_v[before_v.len() - 1..]);
            found_affix = true;
        } else if is_bare_street_affix(last) && before_v.len() >= 3 {
            for take_n in [3usize, 2] {
                if before_v.len() > take_n {
                    push_side(&before_v[before_v.len() - take_n..]);
                    found_affix = true;
                }
            }
        }
    }
    if !found_affix && top_has_matched_zip {
        for take_n in [2usize, 1] {
            if before_v.len() > take_n {
                let st_off = before_v.len() - take_n;
                if take_n == 1 && before_v[st_off].0.chars().count() < 5 {
                    continue;
                }
                push_side(&before_v[st_off..]);
            }
        }
    }
}

fn collect_hn_street_slices(
    q: &RescueQuery<'_>,
    hn_i: usize,
    blocked: u64,
    top_has_matched_zip: bool,
) -> Vec<(Vec<String>, u64)> {
    let RescueQuery {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
    } = *q;
    let mut after: Vec<(String, usize)> = Vec::new();
    for j in (hn_i + 1)..tokens.len().min(hn_i + 10) {
        if j < 64 && (unit_mask & (1u64 << j)) != 0 {
            if !after.is_empty() || (clause_break_mask & (1u64 << j)) != 0 {
                break;
            }
            continue;
        }
        if (j < 64 && (blocked & (1u64 << j)) != 0)
            || is_zip_plus4_extension(tokens, j)
            || is_house_number_prefix(tokens, j)
        {
            break;
        }
        after.push((tokens[j].clone(), j));
        if (j < 64 && (clause_break_mask & (1u64 << j)) != 0) || after.len() >= 7 {
            break;
        }
    }

    let mut before: Vec<(String, usize)> = Vec::new();
    let mut before_mask = 0u64;
    if hn_i > 0 {
        let mut j = hn_i - 1;
        loop {
            if j < 64 && (unit_mask & (1u64 << j)) != 0 {
                if !before.is_empty() || (clause_break_mask & (1u64 << j)) != 0 || j == 0 {
                    break;
                }
                j -= 1;
                continue;
            }
            let is_blocked_j = j < 64 && (blocked & (1u64 << j)) != 0;
            let allow_city_named_street = is_blocked_j
                && (j < 64 && (global_query_zip_mask & (1u64 << j)) == 0)
                && (j < 64 && (unit_mask & (1u64 << j)) == 0)
                && (tokens[j.saturating_sub(2)..j]
                    .iter()
                    .any(|t| is_bare_street_affix(t))
                    || tokens[hn_i + 1..].iter().any(|t| t == &tokens[j]));
            if (is_blocked_j && !allow_city_named_street) || is_zip_plus4_extension(tokens, j) {
                break;
            }
            if !before.is_empty() && j < 64 && (clause_break_mask & (1u64 << j)) != 0 {
                break;
            }
            if !is_house_number_prefix(tokens, j) {
                before.push((tokens[j].clone(), j));
            }
            if j < 64 {
                before_mask |= 1u64 << j;
            }
            if j == 0 || before.len() >= 6 {
                break;
            }
            j -= 1;
        }
        before.reverse();
    }

    let after_strs: Vec<String> = after.iter().map(|(s, _)| s.clone()).collect();
    let before_strs: Vec<String> = before.iter().map(|(s, _)| s.clone()).collect();
    let after_mask = slice_mask(&after);
    let mut side_cands: Vec<(Vec<String>, u64)> = Vec::new();
    let push_full = |out: &mut Vec<(Vec<String>, u64)>, v: Vec<String>, m: u64| {
        if has_alpha_word(&v) && !out.iter().any(|(ex, _)| ex == &v) {
            out.push((v, m));
        }
    };
    match (has_alpha_word(&after_strs), has_alpha_word(&before_strs)) {
        (true, true) => {
            if has_street_affix_tok(&before_strs) && !has_street_affix_tok(&after_strs) {
                push_full(&mut side_cands, before_strs, before_mask);
                push_trimmed_before(&mut side_cands, &before, top_has_matched_zip);
                push_trimmed_after(&mut side_cands, &after, top_has_matched_zip);
            } else if has_street_affix_tok(&after_strs) && !has_street_affix_tok(&before_strs) {
                push_full(&mut side_cands, after_strs, after_mask);
                push_trimmed_after(&mut side_cands, &after, top_has_matched_zip);
                push_trimmed_before(&mut side_cands, &before, top_has_matched_zip);
            } else {
                push_full(&mut side_cands, after_strs, after_mask);
                push_trimmed_after(&mut side_cands, &after, top_has_matched_zip);
                push_full(&mut side_cands, before_strs, before_mask);
                push_trimmed_before(&mut side_cands, &before, top_has_matched_zip);
            }
        }
        (true, false) => {
            push_full(&mut side_cands, after_strs, after_mask);
            push_trimmed_after(&mut side_cands, &after, top_has_matched_zip);
        }
        (false, true) => {
            push_full(&mut side_cands, before_strs, before_mask);
            push_trimmed_before(&mut side_cands, &before, top_has_matched_zip);
        }
        (false, false) => {}
    }
    side_cands
}

pub(super) fn find_rescued_streets(
    q: &RescueQuery<'_>,
    plan: &ShardInterpPlan,
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
    rescue_candidates: &[TxgEntity],
) -> Vec<RescuedStreet> {
    let RescueQuery {
        tokens,
        unit_mask,
        clause_break_mask,
        global_query_zip_mask,
    } = *q;
    let Some((top_interp, top_per_amr, top_mask, top_anchor_pt)) =
        select_rescue_container(plan, amrs, ent_map, global_query_zip_mask, true).or_else(|| {
            select_rescue_container(plan, amrs, ent_map, global_query_zip_mask, false)
        })
    else {
        return Vec::new();
    };
    let top_anchor = Some(top_anchor_pt);
    let mut container_blocked = unit_mask | global_query_zip_mask;
    let mut top_container_norms: Vec<String> = Vec::new();
    for (&ai, hids) in top_interp.amr_indices.iter().zip(top_per_amr.iter()) {
        let m = amrs[ai].mask;
        if (m & top_mask) == 0 {
            continue;
        }
        let has_container_ent = hids.is_empty()
            || hids.iter().any(|hid| {
                ent_map.get(hid).is_some_and(|e| {
                    is_admin_or_subadmin_layer(e.layer) || e.layer == LAYER_POSTALCODE
                })
            });
        let is_container_amr = (m & global_query_zip_mask) != 0
            || (!attr_has_street_suffix(&amrs[ai].row.norm) && has_container_ent);
        if is_container_amr {
            container_blocked |= m;
            let norm = amrs[ai].row.norm.clone();
            if !norm.is_empty() && !top_container_norms.contains(&norm) {
                top_container_norms.push(norm);
            }
        }
    }

    let unmapped_hns = extract_unmapped_house_numbers(tokens, container_blocked);
    let cand_hns: Vec<(usize, &String)> = unmapped_hns
        .iter()
        .filter(|(idx, _)| *idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
        .take(6)
        .map(|(i, s)| (*i, s))
        .collect();
    let top_has_matched_zip =
        global_query_zip_mask != 0 && (top_mask & global_query_zip_mask) != 0;
    let max_anchor_dist_m = if top_has_matched_zip {
        let mut best_rad = 8_000.0f64;
        for (&ai, hids) in top_interp.amr_indices.iter().zip(top_per_amr.iter()) {
            let amr = &amrs[ai];
            if (amr.mask & global_query_zip_mask) == 0 {
                continue;
            }
            let area = amr.row.footprint.area_steradians();
            let min_pop = hids
                .iter()
                .filter_map(|hid| ent_map.get(hid))
                .filter(|e| e.layer == LAYER_POSTALCODE)
                .map(|e| e.popularity())
                .fold(1.0f64, f64::min);
            best_rad = best_rad.max(postcode_effective_radius_m(area, min_pop));
        }
        best_rad
    } else {
        8_000.0
    };
    let max_anchor_km = max_anchor_dist_m / 1000.0;
    let allow_no_hn_city_rescue = cand_hns.is_empty()
        && !top_has_matched_zip
        && global_query_zip_mask == 0
        && top_interp.focus_area_sr < 2.5e-3;
    if cand_hns.is_empty() && !top_has_matched_zip && !allow_no_hn_city_rescue {
        return Vec::new();
    }

    let total_nonstop = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            !is_zip_plus4_extension(tokens, i)
                && !is_house_number_prefix(tokens, i)
                && !texspace_text::is_stopword(t)
        })
        .count()
        .max(1);
    let anchor_ctx = RescueAnchorCtx {
        blocked: container_blocked,
        total_nonstop,
        top_has_matched_zip,
        top_anchor_pt,
        max_anchor_km,
    };
    let mut by_name: RescueByName = HashMap::new();
    if cand_hns.is_empty() && (top_has_matched_zip || allow_no_hn_city_rescue) {
        run_no_hn_street_postcode_rescue(q, &anchor_ctx, rescue_candidates, &mut by_name);
    }

    let core_of = |s: &str| -> String {
        s.split_whitespace()
            .filter(|t| !is_bare_street_affix(t))
            .collect::<Vec<_>>()
            .join(" ")
    };

    for &(hn_i, hn_str) in &cand_hns {
        let side_cands =
            collect_hn_street_slices(q, hn_i, container_blocked, top_has_matched_zip);
        let hn_mask = if hn_i < 64 { 1u64 << hn_i } else { 0 };
        for (street_toks, street_mask) in side_cands {
            let explained_mask = container_blocked | hn_mask | street_mask;
            let covered_strs: Vec<&str> = tokens
                .iter()
                .enumerate()
                .filter(|&(i, _)| i < 64 && (explained_mask & (1u64 << i)) != 0)
                .map(|(_, t)| t.as_str())
                .collect();
            let unexplained_nonstop = tokens
                .iter()
                .enumerate()
                .filter(|&(i, t)| {
                    i < 64
                        && (explained_mask & (1u64 << i)) == 0
                        && !covered_strs.contains(&t.as_str())
                        && !is_zip_plus4_extension(tokens, i)
                        && !is_house_number_prefix(tokens, i)
                        && !texspace_text::is_stopword(t)
                })
                .count();
            let has_st_affix = has_street_affix_tok(&street_toks);
            let strict_bare_zip_rescue =
                top_has_matched_zip && !has_st_affix && unexplained_nonstop > 2;
            let max_unexplained = if top_has_matched_zip {
                if has_st_affix { 14 } else { 6 }
            } else if has_st_affix {
                if clause_break_mask != 0 { 10 } else { 4 }
            } else {
                1
            };
            if unexplained_nonstop > max_unexplained {
                continue;
            }
            let min_eff = if strict_bare_zip_rescue { 0.94 } else { 0.83 };
            let explained_ratio = ((total_nonstop.saturating_sub(unexplained_nonstop)) as f64
                / total_nonstop as f64)
                .clamp(0.35, 1.0);
            let q_dir = street_toks
                .first()
                .and_then(|t| canonical_dir_str(t))
                .or_else(|| street_toks.last().and_then(|t| canonical_dir_str(t)));
            let target_core = core_of(&normalize_attribute(&street_toks.join(" ")));
            let target_phon = double_metaphone(&target_core);
            let q_is_ascii = street_toks.iter().all(|t| t.is_ascii());

            for st in rescue_candidates {
                let sn = normalize_attribute(&st.name);
                let mut eff = score_local_street_rescue(&street_toks, &sn, q_dir);
                if q_is_ascii && has_non_latin_script(&st.name) {
                    for rom in romanize_to_latin_variants(&st.name) {
                        let r_eff = score_local_street_rescue(&street_toks, &rom, q_dir);
                        if r_eff > eff {
                            eff = r_eff;
                        }
                    }
                }
                if eff < 0.83
                    && street_toks.len() >= 2
                    && target_core.len() >= 5
                    && !target_phon.0.is_empty()
                {
                    let sn_core = core_of(&sn);
                    if sn_core.len() >= 5
                        && double_metaphone(&sn_core).0 == target_phon.0
                        && jaro_winkler(&target_core, &sn_core) >= 0.86
                    {
                        eff = eff.max(0.85);
                    } else if q_is_ascii && has_non_latin_script(&st.name) {
                        for rom in romanize_to_latin_variants(&st.name) {
                            let rc = core_of(&rom);
                            if rc.len() >= 5
                                && double_metaphone(&rc).0 == target_phon.0
                                && jaro_winkler(&target_core, &rc) >= 0.86
                            {
                                eff = eff.max(0.85);
                                break;
                            }
                        }
                    }
                }
                if eff < min_eff {
                    continue;
                }
                let d_km = haversine_meters(top_anchor_pt.0, top_anchor_pt.1, st.lat, st.lon) / 1000.0;
                if strict_bare_zip_rescue {
                    let strict_max_km = if top_has_matched_zip {
                        max_anchor_km.clamp(5.0, 8.5)
                    } else {
                        5.0
                    };
                    if d_km > strict_max_km {
                        continue;
                    }
                    let cand_dist: Vec<&str> = sn
                        .split_whitespace()
                        .filter(|t| {
                            !is_bare_street_affix(t)
                                && !texspace_text::is_stopword(t)
                                && (t.len() >= 4 || texspace_text::contains_cjk(t))
                        })
                        .collect();
                    let all_verbatim = !cand_dist.is_empty()
                        && cand_dist
                            .iter()
                            .any(|t| t.len() >= 5 || texspace_text::contains_cjk(t))
                        && cand_dist
                            .iter()
                            .all(|ct| street_toks.iter().any(|qt| qt.as_str() == *ct));
                    if !all_verbatim {
                        continue;
                    }
                }
                let dist_pen = if d_km > max_anchor_km {
                    -0.15
                } else {
                    0.03 / (1.0 + d_km / 2.0)
                };
                upsert_rescue_entry(
                    &mut by_name,
                    (sn, hn_str.clone()),
                    RescueScore {
                        sim: eff + dist_pen,
                        unexplained_nonstop,
                        explained_ratio,
                        explained_mask,
                        has_st_affix,
                    },
                    st,
                );
            }
        }
    }
    if by_name.is_empty() && !cand_hns.is_empty() && top_has_matched_zip {
        run_no_hn_street_postcode_rescue(q, &anchor_ctx, rescue_candidates, &mut by_name);
    }

    let mut scored: Vec<RescuedStreet> = by_name
        .into_iter()
        .map(|((_, hn_val), mut bucket)| {
            bucket.segs.sort_by(|a, b| {
                haversine_meters(a.lat, a.lon, top_anchor_pt.0, top_anchor_pt.1)
                    .total_cmp(&haversine_meters(b.lat, b.lon, top_anchor_pt.0, top_anchor_pt.1))
                    .then_with(|| a.hilbert_id.cmp(&b.hilbert_id))
            });
            bucket.segs.truncate(8);
            RescuedStreet {
                segs: bucket.segs,
                hn: hn_val,
                sim: bucket.score.sim,
                anchor: top_anchor,
                max_anchor_dist_m,
                unexplained_nonstop: bucket.score.unexplained_nonstop,
                explained_ratio: bucket.score.explained_ratio,
                explained_mask: bucket.score.explained_mask,
                has_st_affix: bucket.score.has_st_affix,
                container_norms: top_container_norms.clone(),
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        b.sim
            .total_cmp(&a.sim)
            .then_with(|| a.unexplained_nonstop.cmp(&b.unexplained_nonstop))
            .then_with(|| a.segs[0].hilbert_id.cmp(&b.segs[0].hilbert_id))
    });
    if scored.first().is_some_and(|top| top.sim >= 0.985) {
        scored.retain(|x| x.sim >= 0.98);
    }
    scored.truncate(6);
    scored
}
