//! S2 CellUnion DFS interpretation engine, pooled rooftop/parcel lookup, and street interpolation.

use std::collections::{BTreeMap, HashMap};

use s2rst::s2::CellId;
use texspace_spatial::{Footprint, S2Footprint, haversine_meters};
use texspace_text::normalize_housenumber;
use texspace_text::query_parse::*;

use crate::format::*;
use super::types::*;

#[derive(Clone, Debug)]
pub(super) struct MatchedAmr {
    pub(super) start: usize,
    pub(super) len: usize,
    pub(super) mask: u64,
    pub(super) text_score: f64,
    pub(super) exact: bool,
    pub(super) row: AttrRow,
}

#[derive(Clone, Debug)]
pub(super) struct Interp {
    pub(super) amr_indices: Vec<usize>,
    pub(super) mask: u64,
    pub(super) idf_sum: f64,
    pub(super) focus: S2Footprint,
    pub(super) focus_area_sr: f64,
}

pub(super) struct ShardInterpPlan {
    pub(super) interp_entities: Vec<(Interp, Vec<Vec<u32>>)>,
    pub(super) entity_ids: Vec<u32>,
    pub(super) rescue_s2_cells: Vec<u64>,
}


pub(super) fn run_texspace_dfs(amrs: &[MatchedAmr], max_results: usize) -> Vec<Interp> {
    if amrs.is_empty() {
        return Vec::new();
    }
    // Keep up to top 3 AMRs per distinct token mask so single-token postcodes/cities are NEVER
    // crowded out by 20 overlapping multi-token street aliases!
    let mut by_mask: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (idx, amr) in amrs.iter().enumerate() {
        by_mask.entry(amr.mask).or_default().push(idx);
    }
    let mut order: Vec<usize> = Vec::new();
    for mut group in by_mask.into_values() {
        group.sort_by(|&a, &b| {
            amrs[b]
                .exact
                .cmp(&amrs[a].exact)
                .then_with(|| amrs[b].text_score.total_cmp(&amrs[a].text_score))
                .then_with(|| amrs[b].row.idf_q8.cmp(&amrs[a].row.idf_q8))
        });
        group.truncate(4);
        order.extend(group);
    }
    order.sort_by(|&a, &b| {
        amrs[b]
            .len
            .cmp(&amrs[a].len)
            .then_with(|| amrs[b].exact.cmp(&amrs[a].exact))
            .then_with(|| amrs[b].row.idf_q8.cmp(&amrs[a].row.idf_q8))
    });
    order.truncate(48);

    let mut out: Vec<Interp> = Vec::new();
    let mut states = 0usize;
    let max_states = 1_500usize;

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        pos: usize,
        order: &[usize],
        amrs: &[MatchedAmr],
        cur_indices: &mut Vec<usize>,
        cur_mask: u64,
        cur_idf: f64,
        cur_focus: Option<&S2Footprint>,
        states: &mut usize,
        max_states: usize,
        out: &mut Vec<Interp>,
    ) {
        if *states >= max_states {
            return;
        }
        if let Some(fp) = cur_focus {
            out.push(Interp {
                amr_indices: cur_indices.clone(),
                mask: cur_mask,
                idf_sum: cur_idf,
                focus: fp.clone(),
                focus_area_sr: fp.area_steradians(),
            });
        }
        if cur_indices.len() >= 6 {
            return;
        }
        for k in pos..order.len() {
            if *states >= max_states {
                break;
            }
            let ai = order[k];
            let amr = &amrs[ai];
            if (cur_mask & amr.mask) != 0
                || cur_indices
                    .iter()
                    .any(|&prev_i| amrs[prev_i].row.norm == amr.row.norm)
            {
                continue;
            }
            *states += 1;
            let next_fp = match cur_focus {
                None => amr.row.footprint.clone(),
                Some(fp) => {
                    let inter = fp.intersect(&amr.row.footprint);
                    if inter.is_empty() {
                        continue;
                    }
                    inter
                }
            };
            cur_indices.push(ai);
            dfs(
                k + 1,
                order,
                amrs,
                cur_indices,
                cur_mask | amr.mask,
                cur_idf + amr.row.idf() * amr.text_score,
                Some(&next_fp),
                states,
                max_states,
                out,
            );
            cur_indices.pop();
        }
    }

    let mut cur = Vec::new();
    dfs(
        0,
        &order,
        amrs,
        &mut cur,
        0,
        0.0,
        None,
        &mut states,
        max_states,
        &mut out,
    );

    out.sort_by(|a, b| {
        b.mask
            .count_ones()
            .cmp(&a.mask.count_ones())
            .then_with(|| b.idf_sum.total_cmp(&a.idf_sum))
            .then_with(|| a.focus_area_sr.total_cmp(&b.focus_area_sr))
    });
    // Keep at most 2 distinct interpretations per identical token bitmask so diverse street aliases
    // and postcode/commune combinations all survive into Stage 4!
    let mut mask_counts: HashMap<u64, usize> = HashMap::new();
    let mut deduped: Vec<Interp> = Vec::with_capacity(max_results);
    for interp in out {
        let cnt = mask_counts.entry(interp.mask).or_insert(0);
        if *cnt < 2 {
            *cnt += 1;
            deduped.push(interp);
            if deduped.len() >= max_results {
                break;
            }
        }
    }
    deduped
}

pub(super) fn footprint_to_ranges(fp: &S2Footprint) -> Vec<(u64, u64)> {
    fp.cells()
        .iter()
        .map(|&c| {
            let cid = CellId(c);
            (cid.range_min().0, cid.range_max().0)
        })
        .collect()
}

#[inline]
pub(super) fn cell_overlaps_ranges(cell: u64, ranges: &[(u64, u64)]) -> bool {
    let cid = CellId(cell);
    let cmin = cid.range_min().0;
    let cmax = cid.range_max().0;
    ranges
        .iter()
        .any(|&(rmin, rmax)| cmin <= rmax && cmax >= rmin)
}

#[inline]
pub(super) fn block_overlaps_ranges(first: u64, last: u64, ranges: &[(u64, u64)]) -> bool {
    let fmin = CellId(first).range_min().0;
    let lmax = CellId(last).range_max().0;
    ranges
        .iter()
        .any(|&(rmin, rmax)| fmin <= rmax && lmax >= rmin)
}

type InterpAnchors = (Option<(f64, f64)>, Option<(f64, f64)>);

/// Narrowest administrative container anchor for spatial tiebreaking inside an interpretation.
/// Returns `(anchor_center, fine_unit_postcode_center)`.
/// Fine unit postcodes (UK/CA/NL ~50-150 m) outrank all broader admin layers!
pub(super) fn compute_interp_anchor(
    interp: &Interp,
    per_amr_hids: &[Vec<u32>],
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
) -> InterpAnchors {
    let mut best: Option<(u8, f64, (f64, f64))> = None;
    let mut fine_unit_pt: Option<(f64, f64)> = None;
    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
        let amr = &amrs[amr_idx];
        if attr_has_street_suffix(&amr.row.norm) {
            continue;
        }
        let area_sr = amr.row.footprint.area_steradians().max(1e-11);
        let is_fine_pc = is_fine_unit_postcode(&amr.row.norm) || (area_sr > 0.0 && area_sr < 4.0e-9);
        let group_has_loc = hids.iter().filter_map(|id| ent_map.get(id)).any(|e| {
            matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD)
        });
        for e in hids.iter().filter_map(|id| ent_map.get(id)) {
            if e.layer == LAYER_POSTALCODE && is_fine_pc && fine_unit_pt.is_none() {
                fine_unit_pt = Some((e.lat, e.lon));
            }
            let rank = match e.layer {
                LAYER_POSTALCODE if is_fine_pc => 6,
                LAYER_LOCALITY if e.popularity() < 0.72 && area_sr < 5.0e-6 => 5,
                LAYER_POSTALCODE => 4,
                LAYER_NEIGHBOURHOOD if !group_has_loc => 3,
                LAYER_MACROHOOD => 2,
                LAYER_LOCALITY => 1,
                _ => 0,
            };
            if rank == 0 {
                continue;
            }
            let pop = e.popularity();
            let better = match best {
                None => true,
                Some((br, bp, _)) => rank > br || (rank == br && pop > bp),
            };
            if better {
                best = Some((rank, pop, (e.lat, e.lon)));
            }
        }
    }
    let anchor = best
        .map(|(_, _, pt)| pt)
        .or_else(|| interp.focus.approx_center());
    (anchor, fine_unit_pt)
}

pub(super) fn collect_street_hn_candidates(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_start: usize,
    covered_mask: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_u = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let (eff_hn, _) = effective_housenumber_for_street(tokens, tok_idx, hn, street_start);
    if let Some((range_hn, end_hn, end_idx)) =
        parse_adjacent_house_range(tokens, tok_idx, street_start, 200)
    {
        let a_str = tokens[tok_idx].as_str();
        let b_str = tokens[end_idx].as_str();
        let n1: u32 = a_str.parse().unwrap_or(0);
        let n2: u32 = b_str.parse().unwrap_or(0);
        let is_short_same_parity =
            a_str.len() == 1 && b_str.len() <= 2 && n2 > n1 && (n1 % 2 == n2 % 2);
        let prefers_block_lot = (a_str.len() >= 2 || b_str.len() >= 3)
            && (b_str.starts_with('0') || n2 <= n1 || (n1 % 2 != n2 % 2));
        push_u(range_hn);
        if !is_short_same_parity && a_str.len() <= 3 && (2..=4).contains(&b_str.len()) {
            let joined = format!("{a_str}{b_str}");
            if prefers_block_lot {
                push_u(joined);
                push_u(eff_hn.clone());
                push_u(end_hn);
            } else {
                push_u(eff_hn.clone());
                push_u(end_hn);
                push_u(joined);
            }
        } else {
            push_u(eff_hn.clone());
            push_u(end_hn);
        }
    } else if let Some((zone_hn, _)) =
        try_hyphenated_zone_prefix(tokens, tok_idx, &eff_hn, covered_mask)
    {
        push_u(zone_hn);
        push_u(eff_hn);
    } else {
        push_u(eff_hn);
    }
    out
}

pub(super) enum HouseHit<'a> {
    Parcel(&'a TxgAddr),
    Rooftop(&'a TxgAddr),
    Interpolated {
        lat: f64,
        lon: f64,
        postcode: Option<String>,
    },
    /// Unverified bare-street polyline snap when no exact or bracketing/nearby house number
    /// existed on the street; callers only promote this to `"interpolated"` when the query
    /// has full geographic agreement (0 conflicting tokens).
    StreetSnap {
        lat: f64,
        lon: f64,
    },
}

/// Pool exact/interpolated address resolution across all sibling segments of a street name,
/// preferring postcode-concordant rooftops closest to `anchor_center`!
pub(super) fn resolve_house_pooled<'a>(
    segs: &[&TxgEntity],
    hn_cands: &[String],
    addrs: &[&'a TxgAddr],
    query_postcodes: &[String],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> Option<HouseHit<'a>> {
    let dist_to_anchor = |lat: f64, lon: f64| -> f64 {
        anchor_center
            .map(|(ala, alo)| haversine_meters(ala, alo, lat, lon))
            .unwrap_or(0.0)
    };

    // 1. Exact parcel / rooftop match across candidate house numbers (range, block-lot, primary).
    // IMPORTANT: Hyphenated building ranges (`"2-40"`, `"7-9"`) MUST match verbatim (NEVER strip
    // `-` via `normalize_housenumber`, which would turn `"2-40"` into `"240"` or `"7-9"` into `"79"`!).
    // Candidate priority `ci` (exact `"2-40"` > start `"2"` > end `"40"`) takes precedence over
    // distance within the same postcode tier.
    let mut best_exact: Option<(u8, usize, f64, &'a TxgAddr)> = None;
    for (ci, cand) in hn_cands.iter().enumerate() {
        let is_hyphen_range = cand.contains('-');
        let hn_norm = if is_hyphen_range {
            cand.trim().to_ascii_lowercase()
        } else {
            normalize_housenumber(cand)
        };
        for &a in addrs {
            let matched = if is_hyphen_range {
                a.housenumber.trim().eq_ignore_ascii_case(&hn_norm)
            } else {
                normalize_housenumber(&a.housenumber) == hn_norm
            };
            if !matched {
                continue;
            }
            let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
            let pc_tier = match pc_conc {
                PostcodeConcordance::Exact => 0u8,
                PostcodeConcordance::Unknown => 1u8,
                PostcodeConcordance::SamePrefix => 2u8,
                PostcodeConcordance::Conflict => 3u8,
            };
            // Fine unit postcode (~50-150 m): demote rooftops > 1.5 km away from unit postcode.
            let unit_pen = fine_unit_center
                .filter(|&(fla, flo)| haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0)
                .map(|_| 4u8)
                .unwrap_or(0u8);
            let kind_tier = if a.is_parcel { 0u8 } else { 1u8 };
            let tier = (pc_tier + unit_pen) * 2 + kind_tier;
            let d = dist_to_anchor(a.lat, a.lon);
            let better = match best_exact {
                None => true,
                Some((bt, bci, bd, _)) => {
                    tier < bt || (tier == bt && (ci < bci || (ci == bci && d < bd)))
                }
            };
            if better {
                best_exact = Some((tier, ci, d, a));
            }
        }
    }
    // Accept non-conflicting exact rooftops immediately (`pc_tier <= 2` and within fine unit postcode).
    // If the ONLY exact rooftop actively conflicts with the query postcode (e.g. Paris 75001 vs
    // Saint-Ouen 93400, Brooklyn 11215 vs Manhattan 10014), try postcode-concordant interpolation
    // inside the requested postcode FIRST!
    if let Some((tier, _, _, exact)) = best_exact {
        if tier < 6 {
            return Some(if exact.is_parcel {
                HouseHit::Parcel(exact)
            } else {
                HouseHit::Rooftop(exact)
            });
        }
    }

    // 2. Numeric bracket interpolation between rooftop anchors on the pooled street!
    for cand in hn_cands {
        if cand.contains('-') {
            continue;
        }
        let hn_norm = normalize_housenumber(cand);
        let Ok(target_num) = hn_norm
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<i64>()
        else {
            continue;
        };

        for only_matching_pc in [true, false] {
            if only_matching_pc && query_postcodes.is_empty() {
                continue;
            }
            let mut below: Option<(i64, f64, &TxgAddr)> = None;
            let mut above: Option<(i64, f64, &TxgAddr)> = None;
            for &a in addrs {
                let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
                if only_matching_pc && pc_conc != PostcodeConcordance::Exact {
                    continue;
                }
                if !only_matching_pc && pc_conc == PostcodeConcordance::Conflict {
                    continue;
                }
                if let Some((fla, flo)) = fine_unit_center {
                    if haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0 {
                        continue;
                    }
                }
                let Ok(n) = a
                    .housenumber
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<i64>()
                else {
                    continue;
                };
                let da = dist_to_anchor(a.lat, a.lon);
                if n < target_num {
                    let better = below.is_none_or(|(bn, bd, _)| n > bn || (n == bn && da < bd));
                    if better {
                        below = Some((n, da, a));
                    }
                } else if n > target_num {
                    let better = above.is_none_or(|(an, ad, _)| n < an || (n == an && da < ad));
                    if better {
                        above = Some((n, da, a));
                    }
                }
            }
            if let (Some((bn, _, ba)), Some((an, _, aa))) = (below, above) {
                if an > bn
                    && (an - bn) <= 1_000
                    && haversine_meters(ba.lat, ba.lon, aa.lat, aa.lon) <= 2_500.0
                {
                    let t = ((target_num - bn) as f64 / (an - bn) as f64).clamp(0.0, 1.0);
                    let lat = ba.lat + t * (aa.lat - ba.lat);
                    let lon = ba.lon + t * (aa.lon - ba.lon);
                    let pc = if !ba.postcode.is_empty() {
                        Some(ba.postcode.clone())
                    } else if !aa.postcode.is_empty() {
                        Some(aa.postcode.clone())
                    } else {
                        None
                    };
                    return Some(HouseHit::Interpolated {
                        lat,
                        lon,
                        postcode: pc,
                    });
                }
            }
            let nearest = [below, above]
                .into_iter()
                .flatten()
                .min_by(|a, b| {
                    (a.0 - target_num)
                        .abs()
                        .cmp(&(b.0 - target_num).abs())
                        .then_with(|| a.1.total_cmp(&b.1))
                });
            if let Some((n, _, a)) = nearest {
                if (n - target_num).abs() <= 40 {
                    return Some(HouseHit::Interpolated {
                        lat: a.lat,
                        lon: a.lon,
                        postcode: if a.postcode.is_empty() {
                            None
                        } else {
                            Some(a.postcode.clone())
                        },
                    });
                }
            }
        }
    }

    // 3. Snap bare street polyline onto `fine_unit_center` / `anchor_center` when close (e.g.
    //    Manhattan `6th Ave` inside `10014`, Saint-Ouen `Rue Jean-Jacques Rousseau` inside `93400`),
    //    before falling back to a postcode-conflicting exact rooftop in another city!
    if !segs.is_empty() {
        let (lat, lon) = snap_street_to_anchor(segs, anchor_center, fine_unit_center);
        if anchor_center.is_none_or(|(ala, alo)| haversine_meters(ala, alo, lat, lon) <= 2_500.0) {
            return Some(HouseHit::StreetSnap { lat, lon });
        }
    }
    if let Some((_, _, _, exact)) = best_exact {
        return Some(if exact.is_parcel {
            HouseHit::Parcel(exact)
        } else {
            HouseHit::Rooftop(exact)
        });
    }
    if !segs.is_empty() {
        let (lat, lon) = snap_street_to_anchor(segs, anchor_center, fine_unit_center);
        return Some(HouseHit::StreetSnap { lat, lon });
    }
    None
}

pub(super) fn snap_street_to_anchor(
    segs: &[&TxgEntity],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> (f64, f64) {
    let project_onto_segs = |ala: f64, alo: f64| -> Option<(f64, (f64, f64))> {
        let mut best: Option<(f64, (f64, f64))> = None;
        for st in segs {
            let mut had_seg = false;
            let cos_lat = ala.to_radians().cos().abs().max(0.2);
            for poly_seg in st.polyline_segments() {
                if poly_seg.len() >= 2 {
                    had_seg = true;
                    for w in poly_seg.windows(2) {
                        let (a_la, a_lo) = w[0];
                        let (b_la, b_lo) = w[1];
                        let dx = (b_lo - a_lo) * cos_lat;
                        let dy = b_la - a_la;
                        let denom = dx * dx + dy * dy;
                        let t = if denom > 1e-18 {
                            (((alo - a_lo) * cos_lat * dx + (ala - a_la) * dy) / denom).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let pla = a_la + t * (b_la - a_la);
                        let plo = a_lo + t * (b_lo - a_lo);
                        let d = haversine_meters(ala, alo, pla, plo);
                        if best.is_none_or(|(bd, _)| d < bd) {
                            best = Some((d, (pla, plo)));
                        }
                    }
                }
            }
            if !had_seg {
                let d = haversine_meters(ala, alo, st.lat, st.lon);
                if best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, (st.lat, st.lon)));
                }
            }
        }
        best
    };

    // For fine unit postcodes (UK/CA/NL ~50-150 m): project onto street if within 150 m,
    // otherwise snap straight to the unit postcode centroid (within 5 km)!
    if let Some((fla, flo)) = fine_unit_center {
        if let Some((d, pt)) = project_onto_segs(fla, flo) {
            if d <= 150.0 {
                return pt;
            }
            if d <= 5_000.0 {
                return (fla, flo);
            }
        }
    }

    if let Some((ala, alo)) = anchor_center {
        if let Some((d, pt)) = project_onto_segs(ala, alo) {
            if d <= 5_000.0 {
                return pt;
            }
        }
    }
    let st = segs[0];
    if !st.polyline.is_empty() {
        st.polyline[st.polyline.len() / 2]
    } else {
        (st.lat, st.lon)
    }
}

pub(super) fn resolve_house_on_street<'a>(
    street: &TxgEntity,
    hn: &str,
    addrs: &'a [TxgAddr],
) -> Option<HouseHit<'a>> {
    let refs: Vec<&'a TxgAddr> = addrs.iter().collect();
    let cands = vec![hn.to_string()];
    resolve_house_pooled(&[street], &cands, &refs, &[], None, None)
}
