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
    /// Compact S2 Hilbert focus cells for TEXSPACE Section 5.5 lazy local expansion.
    pub(super) focus_expansion_cells: Vec<u64>,
    pub(super) focus_expansion_center: Option<(f64, f64)>,
    pub(super) focus_expansion_is_address: bool,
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
    // Deduplicate identical `row.norm` spans caused by repeated Schema.org fields
    // (e.g. `"Virginia Beach, VA ... Virginia Beach, Virginia Virginia Beach VA"` or
    // `"Tallinn ... Tallinn ... Tallinn"`), keeping the best occurrence of each distinct
    // normalized attribute so repeated city/state tokens never starve the street AMR out of DFS!
    let mut seen_order_norms: std::collections::HashSet<&str> = std::collections::HashSet::new();
    order.retain(|&idx| seen_order_norms.insert(amrs[idx].row.norm.as_str()));
    order.truncate(64);

    let mut out: Vec<Interp> = Vec::new();
    let mut states = 0usize;
    let max_states = 2_000usize;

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
        if cur_indices.len() >= 9 {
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
    // Keep up to 4 distinct interpretations per identical token bitmask so intersection
    // cross-street directional variants and diverse subset interpretations aren't crowded out!
    let mut mask_counts: HashMap<u64, usize> = HashMap::new();
    let mut deduped: Vec<Interp> = Vec::with_capacity(max_results);
    for interp in out {
        let cnt = mask_counts.entry(interp.mask).or_insert(0);
        if *cnt < 4 {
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
        // Only treat genuine urban unit postcodes (UK full, urban CA `1-9`, NL 6-char) as
        // 100 m fine unit anchors — never rural point postcodes whose S2 point cell happens
        // to be small (`< 4e-9` sr).
        let is_fine_pc = is_fine_unit_postcode(&amr.row.norm);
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

/// Append fallback base stems for suffixed/compound building numbers (e.g. `"11d"` -> `"11"`,
/// Russian `"88k4s3"` -> `"88k4"`, `"88"`) AFTER exact candidates so exact matches always win.
pub(super) fn push_hn_stem_fallbacks(hn: &str, out: &mut Vec<String>) {
    let mut push_u = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let bytes = hn.as_bytes();
    let lead_digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if lead_digits == 0 || lead_digits == bytes.len() {
        return;
    }
    let rest = &bytes[lead_digits..];
    // Compound building/corpus/structure (`88k4s3` -> `88k4`, `88`).
    if let Some(second_alpha) = rest.iter().skip(1).position(|b| b.is_ascii_alphabetic()) {
        let cut = lead_digits + 1 + second_alpha;
        if cut > lead_digits + 1 {
            push_u(hn[..cut].to_string());
        }
    }
    // Single unit/letter or compound tail (`11d` -> `11`, `88k4` -> `88`).
    push_u(hn[..lead_digits].to_string());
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
        push_u(eff_hn.clone());
    } else {
        push_u(eff_hn.clone());
    }
    push_hn_stem_fallbacks(&eff_hn, &mut out);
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
    // Accept exact/unknown-postcode rooftops immediately (`tier < 4`, within fine unit postcode),
    // as well as block-face SamePrefix rooftops within 350 m of a fine unit postcode centroid.
    // Otherwise (SamePrefix in another town/suburb like FR 59127 vs 59540 / AU 3057 vs 3053, or
    // Conflict), try exact-postcode bracket interpolation inside the requested postcode FIRST!
    if let Some((tier, _, _, exact)) = best_exact {
        let near_fine_unit = tier < 6
            && fine_unit_center
                .is_some_and(|(fla, flo)| haversine_meters(fla, flo, exact.lat, exact.lon) <= 350.0);
        if tier < 4 || near_fine_unit {
            return Some(if exact.is_parcel {
                HouseHit::Parcel(exact)
            } else {
                HouseHit::Rooftop(exact)
            });
        }
    }

    // 2. Numeric bracket interpolation between rooftop anchors on the pooled street!
    // Pass 1 (`only_matching_pc = true`): strictly inside the exact requested postcode, BEFORE
    // falling back to a SamePrefix exact rooftop in a neighboring postcode!
    // Pass 2 (`only_matching_pc = false`): non-conflicting postcodes after checking SamePrefix exact.
    for only_matching_pc in [true, false] {
        if !only_matching_pc {
            // Between exact-postcode interpolation and broader non-postcode interpolation: accept a
            // SamePrefix exact rooftop (e.g. adjacent ZIP or Canadian block-face rooftop `V5N4B8`
            // when `V5N5J4` centroid is slightly offset) within 5 km of anchor!
            if let Some((tier, _, d, exact)) = best_exact {
                let is_same_prefix_exact = (tier < 6)
                    || (postcode_concordance(&exact.postcode, query_postcodes)
                        == PostcodeConcordance::SamePrefix);
                if is_same_prefix_exact && (anchor_center.is_none() || d <= 5_000.0) {
                    return Some(if exact.is_parcel {
                        HouseHit::Parcel(exact)
                    } else {
                        HouseHit::Rooftop(exact)
                    });
                }
            }
        }
        if only_matching_pc && query_postcodes.is_empty() {
            continue;
        }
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
            if target_num <= 0 || target_num > 99_999 {
                continue;
            }

            let mut anchors: Vec<(i64, f64, f64, &str)> = Vec::new();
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
                if n > 0 && n <= 99_999 {
                    anchors.push((n, a.lat, a.lon, a.postcode.as_str()));
                }
            }
            if let Some((lat, lon, pc)) =
                resolve_interpolated_txg(&anchors, target_num, segs, anchor_center)
            {
                return Some(HouseHit::Interpolated { lat, lon, postcode: pc });
            }
            // Single-anchor or tight-endpoint fallback (`<= 40` numbers from nearest anchor).
            if let Some((n, la, lo, pc)) = anchors.iter().copied().min_by(|a, b| {
                (a.0 - target_num)
                    .abs()
                    .cmp(&(b.0 - target_num).abs())
                    .then_with(|| dist_to_anchor(a.1, a.2).total_cmp(&dist_to_anchor(b.1, b.2)))
            }) {
                if (n - target_num).abs() <= 40 {
                    return Some(HouseHit::Interpolated {
                        lat: la,
                        lon: lo,
                        postcode: (!pc.is_empty()).then(|| pc.to_string()),
                    });
                }
            }
        }
    }

    // 3. Before snapping blindly to a bare street polyline, keep a genuine SamePrefix exact
    //    rooftop/parcel on the matched street (e.g. Canadian urban plaza postcode slightly offset
    //    along the same boulevard, within <= 8 km) ahead of a house-number-less `StreetSnap`!
    if let Some((_, _, d, exact)) = best_exact {
        let pc_conc = postcode_concordance(&exact.postcode, query_postcodes);
        if pc_conc != PostcodeConcordance::Conflict && (anchor_center.is_none() || d <= 8_000.0) {
            return Some(if exact.is_parcel {
                HouseHit::Parcel(exact)
            } else {
                HouseHit::Rooftop(exact)
            });
        }
    }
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

/// Clean, deduplicate, and outlier-filter numeric street anchors (1:1 parity with `crates/index`).
fn clean_sorted_anchors_txg<'a>(
    anchors: &'a [(i64, f64, f64, &'a str)],
    target: i64,
    same_parity_only: bool,
    focus_center: Option<(f64, f64)>,
) -> Vec<&'a (i64, f64, f64, &'a str)> {
    let mut by_num: HashMap<i64, &'a (i64, f64, f64, &'a str)> = HashMap::new();
    for a in anchors {
        if a.0 <= 0 || a.0 > 99_999 {
            continue;
        }
        if same_parity_only && (a.0 & 1) != (target & 1) {
            continue;
        }
        match by_num.get(&a.0) {
            None => {
                by_num.insert(a.0, a);
            }
            Some(prev) => {
                if let Some((fla, flo)) = focus_center {
                    if haversine_meters(a.1, a.2, fla, flo)
                        < haversine_meters(prev.1, prev.2, fla, flo)
                    {
                        by_num.insert(a.0, a);
                    }
                }
            }
        }
    }
    let mut sorted: Vec<&'a (i64, f64, f64, &'a str)> = by_num.into_values().collect();
    if sorted.len() < 2 {
        return sorted;
    }
    sorted.sort_unstable_by_key(|a| a.0);
    if sorted.len() < 3 {
        return sorted;
    }
    sorted
        .iter()
        .enumerate()
        .filter_map(|(i, &a)| {
            if i > 0 && i + 1 < sorted.len() {
                let prev = sorted[i - 1];
                let next = sorted[i + 1];
                let d_prev = haversine_meters(prev.1, prev.2, a.1, a.2);
                let d_next = haversine_meters(a.1, a.2, next.1, next.2);
                let d_direct = haversine_meters(prev.1, prev.2, next.1, next.2);
                if d_prev.min(d_next) > 500.0 && (d_prev + d_next - d_direct) > 800.0 {
                    return None;
                }
            }
            // Reject extreme endpoint numeric-jump outliers (e.g. a single mis-tagged `43012` at
            // the end of a `420..934` street) that otherwise block clean endpoint extrapolation.
            if (i == 0 || i + 1 == sorted.len()) && sorted.len() >= 4 {
                let adj = if i == 0 { sorted[1] } else { sorted[i - 1] };
                if (a.0 - adj.0).abs() > 5_000
                    && haversine_meters(a.1, a.2, adj.1, adj.2) > 500.0
                {
                    return None;
                }
            }
            let lo = i.saturating_sub(2);
            let hi = (i + 2).min(sorted.len() - 1);
            let has_consistent_neighbor = (lo..=hi).any(|j| {
                if j == i {
                    return false;
                }
                let nb = sorted[j];
                let max_d = ((a.0 - nb.0).abs() as f64 * 15.0).clamp(600.0, 5_000.0);
                haversine_meters(a.1, a.2, nb.1, nb.2) <= max_d
            });
            has_consistent_neighbor.then_some(a)
        })
        .collect()
}

fn project_point_on_slice(pts: &[(f64, f64)], p: (f64, f64)) -> Option<(f64, f64, f64)> {
    let m_per_deg_lat = 111_132.95;
    let m_per_deg_lon = 111_319.49 * p.0.to_radians().cos().abs().max(0.2);
    let mut cum_s = 0.0f64;
    let mut best_s = 0.0f64;
    let mut best_d = f64::INFINITY;
    let mut best_perp = 0.0f64;
    for w in pts.windows(2) {
        let a = w[0];
        let b = w[1];
        let east_m = (b.1 - a.1) * m_per_deg_lon;
        let north_m = (b.0 - a.0) * m_per_deg_lat;
        let seg_len = (east_m * east_m + north_m * north_m).sqrt();
        if seg_len < 1e-3 {
            continue;
        }
        let pe_a = (p.1 - a.1) * m_per_deg_lon;
        let pn_a = (p.0 - a.0) * m_per_deg_lat;
        let proj_t = ((pe_a * east_m + pn_a * north_m) / (seg_len * seg_len)).clamp(0.0, 1.0);
        let q_lat = a.0 + proj_t * (b.0 - a.0);
        let q_lon = a.1 + proj_t * (b.1 - a.1);
        let d = haversine_meters(p.0, p.1, q_lat, q_lon);
        if d < best_d {
            let tx = east_m / seg_len;
            let ty = north_m / seg_len;
            let nx = -ty;
            let ny = tx;
            let off_e = (p.1 - q_lon) * m_per_deg_lon;
            let off_n = (p.0 - q_lat) * m_per_deg_lat;
            best_d = d;
            best_s = cum_s + proj_t * seg_len;
            best_perp = off_e * nx + off_n * ny;
        }
        cum_s += seg_len;
    }
    best_d.is_finite().then_some((best_s, best_d, best_perp))
}

fn point_at_arc_length_slice(pts: &[(f64, f64)], target_s: f64) -> Option<(f64, f64, f64, f64)> {
    let mut cum_s = 0.0f64;
    let mut last_valid = None;
    for w in pts.windows(2) {
        let a = w[0];
        let b = w[1];
        let m_per_deg_lat = 111_132.95;
        let m_per_deg_lon = 111_319.49 * ((a.0 + b.0) * 0.5).to_radians().cos().abs().max(0.2);
        let east_m = (b.1 - a.1) * m_per_deg_lon;
        let north_m = (b.0 - a.0) * m_per_deg_lat;
        let seg_len = (east_m * east_m + north_m * north_m).sqrt();
        if seg_len < 1e-3 {
            continue;
        }
        let nx = -(north_m / seg_len);
        let ny = east_m / seg_len;
        if target_s <= cum_s + seg_len {
            let frac = ((target_s - cum_s) / seg_len).clamp(0.0, 1.0);
            return Some((a.0 + frac * (b.0 - a.0), a.1 + frac * (b.1 - a.1), nx, ny));
        }
        last_valid = Some((b.0, b.1, nx, ny));
        cum_s += seg_len;
    }
    last_valid
}

fn interpolate_along_txg_polylines(
    segs: &[&TxgEntity],
    p1: (f64, f64),
    p2: (f64, f64),
    t: f64,
) -> Option<(f64, f64)> {
    let chord_m = haversine_meters(p1.0, p1.1, p2.0, p2.1);
    let mut best: Option<(f64, (f64, f64))> = None;
    for st in segs {
        for poly in st.polyline_segments() {
            if poly.len() < 2 {
                continue;
            }
            let Some((s1, d1, perp1)) = project_point_on_slice(poly, p1) else {
                continue;
            };
            let Some((s2, d2, perp2)) = project_point_on_slice(poly, p2) else {
                continue;
            };
            if d1 > 120.0 || d2 > 120.0 {
                continue;
            }
            if chord_m > 5.0 && (s2 - s1).abs() < 0.5 * chord_m {
                continue;
            }
            let target_s = s1 + t * (s2 - s1);
            if let Some((q_lat, q_lon, nx, ny)) = point_at_arc_length_slice(poly, target_s) {
                let perp_t = ((1.0 - t) * perp1 + t * perp2).clamp(-80.0, 80.0);
                let m_per_deg_lat = 111_132.95;
                let m_per_deg_lon = 111_319.49 * q_lat.to_radians().cos().abs().max(0.2);
                let out_lat = q_lat + (perp_t * ny) / m_per_deg_lat;
                let out_lon = q_lon + (perp_t * nx) / m_per_deg_lon;
                let cost = d1 + d2;
                if best.is_none_or(|(bc, _)| cost < bc) {
                    best = Some((cost, (out_lat, out_lon)));
                }
            }
        }
    }
    best.map(|(_, pt)| pt)
}

fn find_bracket_interpolation_txg(
    cleaned: &[&(i64, f64, f64, &str)],
    target: i64,
    segs: &[&TxgEntity],
) -> Option<(i64, f64, f64, Option<String>)> {
    if cleaned.len() < 2 {
        return None;
    }
    let pos = cleaned.partition_point(|a| a.0 < target);
    if pos == 0 || pos >= cleaned.len() {
        return None;
    }
    let b = cleaned[pos - 1];
    let a = cleaned[pos];
    let span = a.0 - b.0;
    if span <= 0 || span > 2_500 {
        return None;
    }
    let pair_dist = haversine_meters(b.1, b.2, a.1, a.2);
    let max_plausible = ((span as f64) * 15.0).clamp(1_000.0, 4_500.0);
    if pair_dist > max_plausible {
        return None;
    }
    let t = ((target - b.0) as f64) / (span as f64);
    let pc = if !b.3.is_empty() {
        Some(b.3.to_string())
    } else if !a.3.is_empty() {
        Some(a.3.to_string())
    } else {
        None
    };
    if let Some((pla, plo)) = interpolate_along_txg_polylines(segs, (b.1, b.2), (a.1, a.2), t) {
        return Some((span, pla, plo, pc));
    }
    Some((span, b.1 + t * (a.1 - b.1), b.2 + t * (a.2 - b.2), pc))
}

fn find_capped_extrapolation_txg(
    cleaned: &[&(i64, f64, f64, &str)],
    target: i64,
    segs: &[&TxgEntity],
) -> Option<(f64, f64, Option<String>)> {
    if cleaned.len() < 2 || target <= 0 {
        return None;
    }
    let total_span = (cleaned[cleaned.len() - 1].0 - cleaned[0].0).max(0);
    let max_delta = 250.max((total_span / 8).min(800));
    let pos = cleaned.partition_point(|a| a.0 < target);
    let snap_if_close = |la: f64, lo: f64| -> (f64, f64) {
        let mut best: Option<(f64, (f64, f64))> = None;
        for st in segs {
            for poly in st.polyline_segments() {
                if poly.len() < 2 {
                    continue;
                }
                if let Some((s, d, _)) = project_point_on_slice(poly, (la, lo)) {
                    if d <= 150.0 {
                        if let Some((pla, plo, _, _)) = point_at_arc_length_slice(poly, s) {
                            if best.is_none_or(|(bd, _)| d < bd) {
                                best = Some((d, (pla, plo)));
                            }
                        }
                    }
                }
            }
        }
        best.map(|(_, pt)| pt).unwrap_or((la, lo))
    };
    // Allow capped extrapolation from the nearest valid side either at the ends (`pos == 0` /
    // `pos == len`) OR across an unbridgeable numeric gap (`> 2_500`) where bracketing aborted.
    let try_below = |slice: &[&(i64, f64, f64, &str)]| -> Option<(f64, f64, Option<String>)> {
        if slice.len() < 2 {
            return None;
        }
        let b = slice[slice.len() - 1];
        let ref_idx = slice.len().saturating_sub(8);
        let a = slice[ref_idx];
        let delta = target - b.0;
        let span = b.0 - a.0;
        if delta > 0 && delta <= max_delta && span > 0 && span <= 4_000 {
            let step_dist = haversine_meters(a.1, a.2, b.1, b.2);
            let frac = (delta as f64) / (span as f64);
            let extrap_m = step_dist * frac;
            if extrap_m <= 750.0 || (extrap_m <= 1_500.0 && delta <= total_span / 4) {
                let eff_frac = if extrap_m > 600.0 {
                    frac * (600.0 / extrap_m)
                } else {
                    frac
                };
                let (la, lo) = snap_if_close(
                    b.1 + eff_frac * (b.1 - a.1),
                    b.2 + eff_frac * (b.2 - a.2),
                );
                return Some((la, lo, (!b.3.is_empty()).then(|| b.3.to_string())));
            }
        }
        None
    };
    let try_above = |slice: &[&(i64, f64, f64, &str)]| -> Option<(f64, f64, Option<String>)> {
        if slice.len() < 2 {
            return None;
        }
        let a = slice[0];
        let ref_idx = slice.len().min(8) - 1;
        let b = slice[ref_idx];
        let delta = a.0 - target;
        let span = b.0 - a.0;
        if delta > 0 && delta <= max_delta && span > 0 && span <= 4_000 {
            let step_dist = haversine_meters(a.1, a.2, b.1, b.2);
            let frac = (delta as f64) / (span as f64);
            let extrap_m = step_dist * frac;
            if extrap_m <= 750.0 || (extrap_m <= 1_500.0 && delta <= total_span / 4) {
                let eff_frac = if extrap_m > 600.0 {
                    frac * (600.0 / extrap_m)
                } else {
                    frac
                };
                let (la, lo) = snap_if_close(
                    a.1 - eff_frac * (b.1 - a.1),
                    a.2 - eff_frac * (b.2 - a.2),
                );
                return Some((la, lo, (!a.3.is_empty()).then(|| a.3.to_string())));
            }
        }
        None
    };
    if pos == 0 {
        return try_above(cleaned);
    }
    if pos == cleaned.len() {
        return try_below(cleaned);
    }
    if cleaned[pos].0 - cleaned[pos - 1].0 > 2_500 {
        let d_lo = target - cleaned[pos - 1].0;
        let d_hi = cleaned[pos].0 - target;
        if d_lo <= d_hi {
            return try_below(&cleaned[..pos]).or_else(|| try_above(&cleaned[pos..]));
        } else {
            return try_above(&cleaned[pos..]).or_else(|| try_below(&cleaned[..pos]));
        }
    }
    None
}

/// Partition street entities into spatially connected physical-street clusters (`<= max_link_m`),
/// preventing cross-city pooling of same-named streets in different boroughs/towns (e.g. two
/// distinct `Devonshire Road`s 15 km apart in London or `Hauptstraße`s 10 km apart).
pub(super) fn cluster_street_segments<'a>(
    segs: Vec<&'a TxgEntity>,
    max_link_m: f64,
) -> Vec<Vec<&'a TxgEntity>> {
    let n = segs.len();
    if n <= 1 {
        return if n == 0 { Vec::new() } else { vec![segs] };
    }
    let mut visited = vec![false; n];
    let mut clusters: Vec<Vec<&'a TxgEntity>> = Vec::new();
    let mut queue: Vec<usize> = Vec::new();
    for i in 0..n {
        if visited[i] {
            continue;
        }
        visited[i] = true;
        queue.clear();
        queue.push(i);
        let mut comp: Vec<&'a TxgEntity> = Vec::new();
        let mut head = 0;
        while head < queue.len() {
            let cur = queue[head];
            head += 1;
            comp.push(segs[cur]);
            for j in 0..n {
                if !visited[j]
                    && haversine_meters(segs[cur].lat, segs[cur].lon, segs[j].lat, segs[j].lon)
                        <= max_link_m
                {
                    visited[j] = true;
                    queue.push(j);
                }
            }
        }
        clusters.push(comp);
    }
    clusters
}

fn resolve_interpolated_txg(
    anchors: &[(i64, f64, f64, &str)],
    target: i64,
    segs: &[&TxgEntity],
    focus_center: Option<(f64, f64)>,
) -> Option<(f64, f64, Option<String>)> {
    if anchors.len() < 2 || target <= 0 || target > 99_999 {
        return None;
    }
    let same_clean = clean_sorted_anchors_txg(anchors, target, true, focus_center);
    let any_clean = clean_sorted_anchors_txg(anchors, target, false, focus_center);

    let same_br = find_bracket_interpolation_txg(&same_clean, target, segs);
    let any_br = find_bracket_interpolation_txg(&any_clean, target, segs);

    match (same_br, any_br) {
        (Some((s_span, sla, slo, spc)), Some((a_span, ala, alo, apc))) => {
            if s_span <= 60 || s_span <= a_span * 2 {
                return Some((sla, slo, spc));
            } else {
                return Some((ala, alo, apc));
            }
        }
        (Some((_, sla, slo, spc)), None) => return Some((sla, slo, spc)),
        (None, Some((_, ala, alo, apc))) => return Some((ala, alo, apc)),
        (None, None) => {}
    }

    find_capped_extrapolation_txg(&same_clean, target, segs)
        .or_else(|| find_capped_extrapolation_txg(&any_clean, target, segs))
}
