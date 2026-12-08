//! S2 CellUnion DFS interpretation engine, pooled rooftop/parcel lookup, and street interpolation.

use std::collections::{BTreeMap, HashMap};

use s2rst::s2::CellId;
use texspace_spatial::{Footprint, S2Footprint, haversine_meters};
use texspace_text::normalize_housenumber;
use texspace_text::query_parse::*;

use crate::format::*;
use super::admin::closest_point_on_segs;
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
    // Principled selectivity + multi-token specificity ordering:
    // - Tier 0: Postal codes (tiny & unambiguous), ALL street AMRs (regardless of footprint area,
    //   so common streets like `"Main St"` / `"Calle Mayor"` / `"Via Roma"` are never demoted!),
    //   and exact multi-token spans (`len >= 2`, preserving commercial venues & landmarks).
    // - Tier 1: Compact exact single-token localities/neighborhoods (`area < 5e-4`).
    // - Tier 2: Broad regions/countries and fuzzy fallbacks.
    let amr_priority = |amr: &MatchedAmr| -> u8 {
        let area = amr.row.footprint.area_steradians();
        let is_st = attr_has_street_suffix(&amr.row.norm);
        let is_pc = (4..=8).contains(&amr.row.norm.len())
            && amr.row.norm.bytes().all(|b| b.is_ascii_digit())
            || is_fine_unit_postcode(&amr.row.norm);
        if is_pc || is_st || (amr.exact && amr.len >= 2) {
            0
        } else if amr.exact && area < 5.0e-4 {
            1
        } else {
            2
        }
    };
    order.sort_by(|&a, &b| {
        amr_priority(&amrs[a])
            .cmp(&amr_priority(&amrs[b]))
            .then_with(|| amrs[b].len.cmp(&amrs[a].len))
            .then_with(|| amrs[b].exact.cmp(&amrs[a].exact))
            .then_with(|| amrs[b].row.idf_q8.cmp(&amrs[a].row.idf_q8))
            .then_with(|| amrs[a].start.cmp(&amrs[b].start))
    });
    // Deduplicate identical `row.norm` spans caused by repeated Schema.org fields
    // (e.g. `"Virginia Beach, VA ... Virginia Beach, Virginia Virginia Beach VA"`), while
    // keeping at most one disjoint trailing occurrence when the leftmost occurrence overlaps
    // a strictly longer multi-token span (e.g. `"Zürich Hauptbahnhof, Zürich"`, `"London Bridge,
    // London"` so `["zurich hauptbahnhof", "zurich"]` can combine cleanly; `dfs` itself prevents
    // choosing the same `row.norm` twice inside one interpretation).
    let mut seen_order_norms: std::collections::HashMap<&str, (usize, u64, usize)> =
        std::collections::HashMap::new();
    let order_snap = order.clone();
    order.retain(|&idx| {
        let norm = amrs[idx].row.norm.as_str();
        let mask = amrs[idx].mask;
        let len = amrs[idx].len;
        match seen_order_norms.get_mut(norm) {
            None => {
                seen_order_norms.insert(norm, (1, mask, len));
                true
            }
            Some((cnt, first_mask, first_len)) => {
                if *cnt < 2
                    && (*first_mask & mask) == 0
                    && order_snap.iter().any(|&o| {
                        amrs[o].len > *first_len && (amrs[o].mask & *first_mask) != 0
                    })
                {
                    *cnt += 1;
                    true
                } else {
                    false
                }
            }
        }
    });
    order.truncate(64);

    // Precompute exact suffix token-mask unions for zero-loss branch-and-bound pruning.
    let mut suffix_mask = vec![0u64; order.len() + 1];
    for k in (0..order.len()).rev() {
        suffix_mask[k] = suffix_mask[k + 1] | amrs[order[k]].mask;
    }

    struct DfsState<'a> {
        order: &'a [usize],
        suffix_mask: &'a [u64],
        amrs: &'a [MatchedAmr],
        cur_indices: Vec<usize>,
        states: usize,
        best_cov: u32,
        max_states: usize,
        out: Vec<Interp>,
    }

    impl DfsState<'_> {
        fn visit(&mut self, pos: usize, cur_mask: u64, cur_idf: f64, cur_focus: Option<&S2Footprint>) {
            if self.states >= self.max_states {
                return;
            }
            if let Some(fp) = cur_focus {
                let cov = cur_mask.count_ones();
                if cov > self.best_cov {
                    self.best_cov = cov;
                }
                self.out.push(Interp {
                    amr_indices: self.cur_indices.clone(),
                    mask: cur_mask,
                    idf_sum: cur_idf,
                    focus: fp.clone(),
                    focus_area_sr: fp.area_steradians(),
                });
            }
            if self.cur_indices.len() >= 9 || pos >= self.order.len() {
                return;
            }
            // Exact zero-loss branch-and-bound: prune only when even taking ALL remaining AMRs cannot
            // come within 3 tokens of `best_cov` (preserving every street, zip & phantom backup consumer).
            if self.best_cov >= 5
                && (cur_mask | self.suffix_mask[pos]).count_ones() + 3 < self.best_cov
            {
                return;
            }
            for k in pos..self.order.len() {
                if self.states >= self.max_states {
                    break;
                }
                if self.best_cov >= 5
                    && (cur_mask | self.suffix_mask[k]).count_ones() + 3 < self.best_cov
                {
                    break;
                }
                let ai = self.order[k];
                let amr = &self.amrs[ai];
                if (cur_mask & amr.mask) != 0
                    || self
                        .cur_indices
                        .iter()
                        .any(|&prev_i| self.amrs[prev_i].row.norm == amr.row.norm)
                {
                    continue;
                }
                self.states += 1;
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
                self.cur_indices.push(ai);
                self.visit(
                    k + 1,
                    cur_mask | amr.mask,
                    cur_idf + amr.row.idf() * amr.text_score,
                    Some(&next_fp),
                );
                self.cur_indices.pop();
            }
        }
    }

    let mut dfs = DfsState {
        order: &order,
        suffix_mask: &suffix_mask,
        amrs,
        cur_indices: Vec::new(),
        states: 0,
        best_cov: 0,
        max_states: 6_000,
        out: Vec::new(),
    };
    dfs.visit(0, 0, 0.0, None);
    let mut out = dfs.out;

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

/// Physical radius (meters) derived from an S2 footprint's solid angle (`area_sr`) and
/// postcode entity popularity (`pop`): keeps compact urban/suburban postcodes tight at `8 km`,
/// scales wide rural multi-village polygon footprints smoothly up to `16 km`, and grants
/// point-only rural postcodes (`pop < 0.42 && area_sr < 5e-7`) a `12.5 km` rural municipality cap.
#[inline]
pub(super) fn postcode_effective_radius_m(area_sr: f64, pop: f64) -> f64 {
    if !area_sr.is_finite() || area_sr <= 0.0 {
        return if pop < 0.42 { 12_500.0 } else { 8_000.0 };
    }
    let eq_r = 6_371_000.0 * (area_sr / std::f64::consts::PI).sqrt();
    let base = (eq_r * 1.35).clamp(8_000.0, 16_000.0);
    if pop < 0.42 && area_sr < 5.0e-7 {
        base.max(12_500.0)
    } else {
        base
    }
}

#[inline]
pub(super) fn block_overlaps_ranges(first: u64, last: u64, ranges: &[(u64, u64)]) -> bool {
    let fmin = CellId(first).range_min().0;
    let lmax = CellId(last).range_max().0;
    ranges
        .iter()
        .any(|&(rmin, rmax)| fmin <= rmax && lmax >= rmin)
}

type InterpAnchors = (Option<(f64, f64)>, Option<(f64, f64)>, u8);

/// Narrowest administrative container anchor for spatial tiebreaking inside an interpretation.
/// Returns `(anchor_center, fine_unit_postcode_center, anchor_rank)`.
/// Fine unit postcodes (UK/CA/NL ~50-150 m) outrank all broader admin layers!
pub(super) fn compute_interp_anchor(
    interp: &Interp,
    per_amr_hids: &[Vec<u32>],
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
    is_address_query: bool,
) -> InterpAnchors {
    // `(rank, area_sr, pop, (lat, lon))`
    let mut best: Option<(u8, f64, f64, (f64, f64))> = None;
    let mut fine_unit_pt: Option<(f64, f64)> = None;
    let mut broader_admin_pts: Vec<(f64, f64)> = Vec::new();
    let mut has_leading_poi = false;
    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
        let amr = &amrs[amr_idx];
        for e in hids.iter().filter_map(|id| ent_map.get(id)) {
            if matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD) {
                broader_admin_pts.push((e.lat, e.lon));
            }
            if !is_address_query && amr.start == 0 && is_poi_layer(e.layer) {
                has_leading_poi = true;
            }
        }
    }
    let has_broader_admin = !broader_admin_pts.is_empty();
    let mut distinct_loc_amrs = 0usize;
    let mut max_loc_area_sr = 0.0f64;
    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
        if hids
            .iter()
            .filter_map(|id| ent_map.get(id))
            .any(|e| matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD))
        {
            distinct_loc_amrs += 1;
            max_loc_area_sr = max_loc_area_sr.max(amrs[amr_idx].row.footprint.area_steradians());
        }
    }
    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
        let amr = &amrs[amr_idx];
        let area_sr = amr.row.footprint.area_steradians().max(1e-11);
        let is_trailing_compact_poi_or_street = has_broader_admin
            && amr.start > 0
            && (has_leading_poi
                || (area_sr < 3.0e-5
                    && (amr.row.norm.ends_with(" sq")
                        || amr.row.norm.ends_with(" plaza")
                        || amr.row.norm.ends_with(" plz")
                        || amr.row.norm.ends_with(" ctr")
                        || amr.row.norm.ends_with(" center"))));
        if attr_has_street_suffix(&amr.row.norm) && !is_trailing_compact_poi_or_street {
            continue;
        }
        // Only treat genuine urban unit postcodes (UK full, urban CA `1-9`, NL 6-char) as
        // 100 m fine unit anchors — never rural point postcodes whose S2 point cell happens
        // to be small (`< 4e-9` sr).
        let is_fine_pc = is_fine_unit_postcode(&amr.row.norm);
        let group_has_loc = hids.iter().filter_map(|id| ent_map.get(id)).any(|e| {
            matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD)
                && (!has_broader_admin
                    || broader_admin_pts
                        .iter()
                        .any(|&(bla, blo)| haversine_meters(e.lat, e.lon, bla, blo) <= 45_000.0))
        });
        let compact_sub_district = distinct_loc_amrs >= 2 && area_sr < 2.0e-5;
        let is_narrow_subcity = !is_address_query
            && distinct_loc_amrs >= 2
            && max_loc_area_sr > 0.0
            && area_sr < max_loc_area_sr * 0.5;
        for e in hids.iter().filter_map(|id| ent_map.get(id)) {
            if e.layer == LAYER_POSTALCODE && is_fine_pc && fine_unit_pt.is_none() {
                fine_unit_pt = Some((e.lat, e.lon));
            }
            let min_broader_d = if has_broader_admin {
                broader_admin_pts
                    .iter()
                    .map(|&(bla, blo)| haversine_meters(e.lat, e.lon, bla, blo))
                    .fold(f64::INFINITY, f64::min)
            } else {
                0.0
            };
            let near_broader = !has_broader_admin || min_broader_d <= 45_000.0;
            let rank = match e.layer {
                LAYER_POSTALCODE if is_fine_pc => 6,
                LAYER_LOCALITY if e.popularity() < 0.72 && area_sr < 5.0e-6 => 5,
                LAYER_POSTALCODE => 4,
                LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD
                    if (!group_has_loc || compact_sub_district) && near_broader =>
                {
                    3
                }
                LAYER_LANDMARK | LAYER_STREET
                    if !group_has_loc
                        && is_trailing_compact_poi_or_street
                        && ((area_sr < 3.0e-5 && near_broader) || min_broader_d <= 20_000.0) =>
                {
                    3
                }
                LAYER_MACROHOOD if !group_has_loc || compact_sub_district => 2,
                LAYER_MACROHOOD => 1,
                LAYER_LOCALITY if is_narrow_subcity && near_broader => 2,
                LAYER_LOCALITY => 1,
                _ => 0,
            };
            if rank == 0 {
                continue;
            }
            let pop = e.popularity();
            let better = match best {
                None => true,
                Some((br, barea, bp, _)) => {
                    rank > br
                        || (rank == br
                            && if rank == 1 && distinct_loc_amrs >= 2 && area_sr < barea * 0.5 {
                                // Prefer a narrower sub-city/borough (`Santa Monica`, `Shibuya`,
                                // `Westminster`, `Cambridge`) over its enclosing megacity!
                                true
                            } else if rank == 1 && distinct_loc_amrs >= 2 && barea < area_sr * 0.5 {
                                false
                            } else {
                                pop > bp
                            })
                }
            };
            if better {
                best = Some((rank, area_sr, pop, (e.lat, e.lon)));
            }
        }
    }
    let anchor_rank = best.map(|(r, _, _, _)| r).unwrap_or(0);
    let anchor = best
        .map(|(_, _, _, pt)| pt)
        .or_else(|| interp.focus.approx_center());
    (anchor, fine_unit_pt, anchor_rank)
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
    street_len: usize,
    clause_break_mask: u64,
    covered_mask: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_u = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let (eff_hn, _) = effective_housenumber_for_street_span(
        tokens,
        tok_idx,
        hn,
        street_start,
        street_len,
        clause_break_mask,
    );
    if let Some((range_hn, end_hn, end_idx)) = parse_adjacent_house_range_span(
        tokens,
        tok_idx,
        street_start,
        street_len,
        200,
        clause_break_mask,
        covered_mask,
    ) {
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
    Parcel(&'a TxgAddr, u8, Option<&'a str>),
    RangedParcel(&'a TxgAddr),
    Rooftop(&'a TxgAddr, u8),
    Interpolated {
        lat: f64,
        lon: f64,
        postcode: Option<String>,
        is_single_anchor: bool,
    },
    /// Unverified bare-street polyline snap when no exact or bracketing/nearby house number
    /// existed on the street; callers only promote this to `"interpolated"` when the query
    /// has full geographic agreement (0 conflicting tokens).
    StreetSnap {
        lat: f64,
        lon: f64,
    },
}

/// Match a query house number candidate against an indexed OSM/Overture/parcel `housenumber`,
/// returning a strict match sub-tier (`Some(0)` = verbatim exact, `Some(1)` = compound range/slash/
/// list part like `"12-14"` / `"12/14"` / `"12;14"` / `"12/2"`, `Some(2)` = pure-numeric base-stem
/// match against an alpha-suffixed building like `"12A"` when exact `"12"` is absent).
fn match_addr_housenumber(
    addr_hn: &str,
    is_hyphen_range: bool,
    hn_norm: &str,
    cand_num_u32: Option<u32>,
) -> Option<u8> {
    let trimmed = addr_hn.trim();
    if is_hyphen_range {
        if trimmed.eq_ignore_ascii_case(hn_norm) {
            return Some(0);
        }
        if trimmed.contains('/') {
            let slash_as_dash = trimmed.replace('/', "-");
            if slash_as_dash.eq_ignore_ascii_case(hn_norm) {
                return Some(0);
            }
        }
        return None;
    }
    if trimmed.eq_ignore_ascii_case(hn_norm) {
        return Some(0);
    }
    let has_multi_num_sep = trimmed
        .as_bytes()
        .windows(2)
        .any(|w| matches!(w[0], b'-' | b'/' | b';' | b',') && w[1].is_ascii_digit())
        || trimmed.contains(" - ")
        || trimmed.contains(" / ");
    if !has_multi_num_sep && normalize_housenumber(trimmed) == hn_norm {
        return Some(0);
    }
    // Semicolon / comma multi-number OSM tags (`"12;14;16"`, `"12, 14"`).
    if trimmed.contains([';', ',']) {
        for part in trimmed.split([';', ',']) {
            if normalize_housenumber(part.trim()) == hn_norm {
                return Some(1);
            }
        }
    }
    // Hyphenated building ranges (`"12-14"`, `"12-16"`, `"10 - 14"`).
    if let Some((left, right)) = trimmed.split_once('-') {
        let l = left.trim();
        let r = right.trim();
        if normalize_housenumber(l) == hn_norm || normalize_housenumber(r) == hn_norm {
            return Some(1);
        }
        if let Some(qn) = cand_num_u32 {
            let n1: u32 = parse_leading_digits(l).unwrap_or(0);
            let n2: u32 = parse_leading_digits(r).unwrap_or(0);
            if n1 > 0
                && n2 > n1
                && (n2 - n1) <= 20
                && qn >= n1
                && qn <= n2
                && ((qn & 1) == (n1 & 1) || (n2 - n1) <= 4)
            {
                return Some(1);
            }
        }
    }
    // Slashed building numbers (`"12/14"`, `"12/2"`, `"12/A"`).
    if let Some((left, right)) = trimmed.split_once('/') {
        let l = left.trim();
        let r = right.trim();
        if normalize_housenumber(l) == hn_norm {
            return Some(1);
        }
        if let Some(qn) = cand_num_u32 {
            if l.bytes().all(|b| b.is_ascii_digit()) && r.bytes().all(|b| b.is_ascii_digit()) {
                let n1: u32 = l.parse().unwrap_or(0);
                let n2: u32 = r.parse().unwrap_or(0);
                if n1 > 0
                    && n2 > n1
                    && (n2 - n1) <= 20
                    && qn >= n1
                    && qn <= n2
                    && ((qn & 1) == (n1 & 1) || (n2 - n1) <= 4)
                {
                    return Some(1);
                }
            }
        }
    }
    // Pure-numeric base-stem match against an alpha-suffixed building (`"12"` -> `"12A"` / `"12 bis"`).
    if cand_num_u32.is_some() {
        let an = normalize_housenumber(trimmed);
        if let Some(rest) = an.strip_prefix(hn_norm) {
            if !rest.is_empty()
                && rest.len() <= 3
                && rest.bytes().all(|b| b.is_ascii_alphabetic())
            {
                return Some(2);
            }
        }
    }
    None
}

#[inline]
fn parse_leading_digits<T: std::str::FromStr>(s: &str) -> Option<T> {
    let n = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    (n > 0).then(|| s[..n].parse().ok()).flatten()
}

type ExactHouseMatch<'a> = (u8, u8, u8, usize, f64, &'a TxgAddr, Option<&'a str>);
type RangedParcelMatch<'a> = (u8, u32, usize, f64, &'a TxgAddr);
type SingleAnchorSnap<'a> = (i64, f64, f64, f64, &'a str, i64);

#[inline]
fn exact_house_hit<'a>(addr: &'a TxgAddr, sub_t: u8, inherited_pc: Option<&'a str>) -> HouseHit<'a> {
    if addr.is_parcel {
        HouseHit::Parcel(addr, sub_t, inherited_pc)
    } else {
        HouseHit::Rooftop(addr, sub_t)
    }
}

fn find_best_exact_and_ranged<'a>(
    hn_cands: &[String],
    addrs: &[&'a TxgAddr],
    query_postcodes: &[String],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> (Option<ExactHouseMatch<'a>>, Option<RangedParcelMatch<'a>>) {
    let dist_to_anchor = |lat: f64, lon: f64| -> f64 {
        anchor_center
            .map(|(ala, alo)| haversine_meters(ala, alo, lat, lon))
            .unwrap_or(0.0)
    };
    let exact_pc_addrs: Vec<(f64, f64, &'a str)> = if query_postcodes.is_empty() {
        Vec::new()
    } else {
        addrs
            .iter()
            .filter(|a| {
                !a.postcode.is_empty()
                    && postcode_concordance(&a.postcode, query_postcodes)
                        == PostcodeConcordance::Exact
            })
            .map(|a| (a.lat, a.lon, a.postcode.as_str()))
            .collect()
    };
    let mut best_exact: Option<ExactHouseMatch<'a>> = None;
    let mut best_range: Option<RangedParcelMatch<'a>> = None;
    for (ci, cand) in hn_cands.iter().enumerate() {
        let is_hyphen_range = cand.contains('-');
        let hn_norm = if is_hyphen_range {
            cand.trim().to_ascii_lowercase()
        } else {
            normalize_housenumber(cand)
        };
        let cand_num_u32 = (!is_hyphen_range && hn_norm.bytes().all(|b| b.is_ascii_digit()))
            .then(|| hn_norm.parse::<u32>().ok())
            .flatten()
            .filter(|&n| n > 0);
        for &a in addrs {
            if a.is_range_anchor {
                continue;
            }
            let match_sub_tier =
                match_addr_housenumber(&a.housenumber, is_hyphen_range, &hn_norm, cand_num_u32);
            let range_span = if match_sub_tier.is_none() && a.is_parcel && a.to_hn > 0 {
                cand_num_u32.and_then(|qn| {
                    let from_n: u32 = parse_leading_digits(&a.housenumber).unwrap_or(0);
                    let span = a.to_hn.saturating_sub(from_n);
                    (from_n > 0
                        && qn > from_n
                        && qn < a.to_hn
                        && span <= 16
                        && ((qn & 1) == (from_n & 1) || span <= 6))
                        .then_some(span)
                })
            } else {
                None
            };
            if match_sub_tier.is_none() && range_span.is_none() {
                continue;
            }
            let mut pc_tier = match postcode_concordance(&a.postcode, query_postcodes) {
                PostcodeConcordance::Exact => 0u8,
                PostcodeConcordance::Unknown => 1u8,
                PostcodeConcordance::SamePrefix => 2u8,
                PostcodeConcordance::Conflict => 3u8,
            };
            let unit_pen = fine_unit_center
                .filter(|&(fla, flo)| haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0)
                .map(|_| 4u8)
                .unwrap_or(0u8);
            // Cadastral parcels frequently leave `postcode` blank even when an OA/Overture
            // rooftop sits right beside them on the same street (`<= 250 m`) or inside the exact
            // fine unit postcode (`<= 350 m`). Promote such co-located exact parcels to `pc_tier = 0`
            // and inherit the co-located exact postcode so rooftop coordinates never beat a 0 m parcel.
            let mut inherited_pc: Option<&'a str> = None;
            if a.is_parcel
                && match_sub_tier == Some(0)
                && pc_tier == 1
                && unit_pen == 0
                && !query_postcodes.is_empty()
            {
                let near_epc = exact_pc_addrs
                    .iter()
                    .filter_map(|&(ela, elo, epc)| {
                        let d_ep = haversine_meters(ela, elo, a.lat, a.lon);
                        (d_ep <= 250.0).then_some((d_ep, epc))
                    })
                    .min_by(|x, y| x.0.total_cmp(&y.0))
                    .map(|(_, epc)| epc);
                let near_fine = fine_unit_center
                    .is_some_and(|(fla, flo)| haversine_meters(fla, flo, a.lat, a.lon) <= 350.0);
                if near_epc.is_some() || near_fine {
                    pc_tier = 0;
                    inherited_pc = near_epc;
                }
            }
            let d = dist_to_anchor(a.lat, a.lon);
            if let Some(sub_t) = match_sub_tier {
                let pc_unit_t = pc_tier + unit_pen;
                let kind_t = if a.is_parcel { 0u8 } else { 1u8 };
                let better = best_exact.is_none_or(|(bpu, bsub, bk, bci, bd, _, _)| {
                    (pc_unit_t, sub_t, kind_t, ci) < (bpu, bsub, bk, bci)
                        || ((pc_unit_t, sub_t, kind_t, ci) == (bpu, bsub, bk, bci) && d < bd)
                });
                if better {
                    best_exact = Some((pc_unit_t, sub_t, kind_t, ci, d, a, inherited_pc));
                }
            } else if let Some(span) = range_span {
                let tier = pc_tier + unit_pen;
                let better = best_range.is_none_or(|(bt, bsp, bci, bd, _)| {
                    (tier, span, ci) < (bt, bsp, bci)
                        || ((tier, span, ci) == (bt, bsp, bci) && d < bd)
                });
                if better {
                    best_range = Some((tier, span, ci, d, a));
                }
            }
        }
    }
    (best_exact, best_range)
}

struct PooledInterpCtx<'a, 'b> {
    segs: &'b [&'b TxgEntity],
    addrs: &'b [&'a TxgAddr],
    query_postcodes: &'b [String],
    exact_pc_pts: &'b [(f64, f64)],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
    best_exact_is_none: bool,
    best_range: Option<RangedParcelMatch<'a>>,
}

fn try_pooled_interp_for_cand<'a>(
    ctx: &PooledInterpCtx<'a, '_>,
    cand: &str,
    only_matching_pc: bool,
    snap_slot: &mut Option<SingleAnchorSnap<'a>>,
) -> Option<HouseHit<'a>> {
    let PooledInterpCtx {
        segs,
        addrs,
        query_postcodes,
        exact_pc_pts,
        anchor_center,
        fine_unit_center,
        best_exact_is_none,
        best_range,
    } = *ctx;
    if cand.contains('-') {
        return None;
    }
    let hn_norm = normalize_housenumber(cand);
    let target_num = parse_leading_digits::<i64>(&hn_norm).filter(|&n| n > 0 && n <= 99_999)?;
    let dist_to_anchor = |lat: f64, lon: f64| -> f64 {
        anchor_center
            .map(|(ala, alo)| haversine_meters(ala, alo, lat, lon))
            .unwrap_or(0.0)
    };

    let mut rooftop_anchors: Vec<(i64, f64, f64, &'a str)> = Vec::new();
    let mut all_anchors: Vec<(i64, f64, f64, &'a str)> = Vec::new();
    let mut exact_range_hit: Option<(f64, f64, f64, &'a str)> = None;
    for &a in addrs {
        let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
        if only_matching_pc {
            let ok = pc_conc == PostcodeConcordance::Exact
                || (pc_conc == PostcodeConcordance::Unknown
                    && exact_pc_pts
                        .iter()
                        .any(|&(ela, elo)| haversine_meters(ela, elo, a.lat, a.lon) <= 1_500.0));
            if !ok {
                continue;
            }
        } else if pc_conc == PostcodeConcordance::Conflict {
            continue;
        }
        if fine_unit_center
            .is_some_and(|(fla, flo)| haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0)
        {
            continue;
        }
        let Some(n) = parse_leading_digits::<i64>(&a.housenumber) else {
            continue;
        };
        if n > 0 && n <= 99_999 {
            if !a.is_range_anchor {
                rooftop_anchors.push((n, a.lat, a.lon, a.postcode.as_str()));
            } else if n == target_num {
                let d_anc = dist_to_anchor(a.lat, a.lon);
                if exact_range_hit.is_none_or(|(bd, _, _, _)| d_anc < bd) {
                    exact_range_hit = Some((d_anc, a.lat, a.lon, a.postcode.as_str()));
                }
            }
            all_anchors.push((n, a.lat, a.lon, a.postcode.as_str()));
        }
    }

    let run_interp =
        |pool: &[(i64, f64, f64, &str)]| -> Option<(i64, bool, f64, f64, Option<String>)> {
            if let Some((ala, alo)) = anchor_center {
                let local_anchors: Vec<(i64, f64, f64, &str)> = pool
                    .iter()
                    .copied()
                    .filter(|a| haversine_meters(ala, alo, a.1, a.2) <= 4_000.0)
                    .collect();
                if local_anchors.len() >= 2 {
                    return resolve_interpolated_txg(&local_anchors, target_num, segs, anchor_center)
                        .or_else(|| resolve_interpolated_txg(pool, target_num, segs, anchor_center));
                }
            }
            resolve_interpolated_txg(pool, target_num, segs, anchor_center)
        };

    let rooftop_res = run_interp(&rooftop_anchors);
    let interp_res = if all_anchors.len() > rooftop_anchors.len() {
        let tight_rooftop = rooftop_res
            .as_ref()
            .is_some_and(|&(sp, extrap, _, _, _)| !extrap && sp <= 40);
        if tight_rooftop {
            rooftop_res.map(|(_, _, la, lo, pc)| (la, lo, pc))
        } else if let Some((_, ela, elo, epc)) = exact_range_hit {
            Some((ela, elo, (!epc.is_empty()).then(|| epc.to_string())))
        } else {
            let all_res = run_interp(&all_anchors);
            match (rooftop_res, all_res) {
                (Some((r_sp, r_ex, rla, rlo, rpc)), Some((a_sp, a_ex, ala, alo, apc))) => {
                    if !a_ex && (r_ex || a_sp.saturating_mul(2) < r_sp) {
                        Some((ala, alo, apc))
                    } else {
                        Some((rla, rlo, rpc))
                    }
                }
                (Some((_, _, rla, rlo, rpc)), None) => Some((rla, rlo, rpc)),
                (None, Some((_, _, ala, alo, apc))) => Some((ala, alo, apc)),
                (None, None) => None,
            }
        }
    } else {
        rooftop_res.map(|(_, _, la, lo, pc)| (la, lo, pc))
    };
    if let Some((lat, lon, pc)) = interp_res {
        if best_exact_is_none {
            if let Some((rtier, rspan, _, _, ranged)) = best_range {
                if rtier < 2
                    && rspan <= 6
                    && haversine_meters(lat, lon, ranged.lat, ranged.lon) <= 10.0
                {
                    return Some(HouseHit::RangedParcel(ranged));
                }
            }
        }
        return Some(HouseHit::Interpolated {
            lat,
            lon,
            postcode: pc,
            is_single_anchor: false,
        });
    }
    if best_exact_is_none {
        if let Some((rtier, rspan, _, _, ranged)) = best_range {
            if rtier < 2 && rspan <= 12 {
                return Some(HouseHit::RangedParcel(ranged));
            }
        }
    }

    let closest_in = |pool: &[(i64, f64, f64, &'a str)]| -> Option<(i64, f64, f64, &'a str)> {
        pool.iter().copied().min_by(|a, b| {
            (a.0 - target_num)
                .abs()
                .cmp(&(b.0 - target_num).abs())
                .then_with(|| dist_to_anchor(a.1, a.2).total_cmp(&dist_to_anchor(b.1, b.2)))
        })
    };
    let best_snap_cand = match (closest_in(&rooftop_anchors), closest_in(&all_anchors)) {
        (Some(r), Some(a)) => {
            if (a.0 - target_num).abs().saturating_mul(2) < (r.0 - target_num).abs() {
                Some(a)
            } else {
                Some(r)
            }
        }
        (Some(r), None) => Some(r),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    if let Some((n, la, lo, pc)) = best_snap_cand {
        let delta = (n - target_num).abs();
        let d_anc = dist_to_anchor(la, lo);
        if snap_slot.is_none_or(|(bd, bda, _, _, _, _)| delta < bd || (delta == bd && d_anc < bda)) {
            *snap_slot = Some((delta, d_anc, la, lo, pc, target_num));
        }
    }
    None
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
    // 1. Exact parcel / rooftop match across candidate house numbers (range, block-lot, primary).
    let (best_exact, best_range) = find_best_exact_and_ranged(
        hn_cands,
        addrs,
        query_postcodes,
        anchor_center,
        fine_unit_center,
    );
    if let Some((pc_unit_t, sub_t, _, _, _, exact, ipc)) = best_exact {
        let near_fine_unit = pc_unit_t < 3
            && fine_unit_center
                .is_some_and(|(fla, flo)| haversine_meters(fla, flo, exact.lat, exact.lon) <= 350.0);
        if pc_unit_t < 2 || near_fine_unit {
            return Some(exact_house_hit(exact, sub_t, ipc));
        }
    }

    // 2. Numeric bracket interpolation & extrapolation between rooftop/range anchors.
    let exact_pc_pts: Vec<(f64, f64)> = if query_postcodes.is_empty() {
        Vec::new()
    } else {
        addrs
            .iter()
            .filter(|a| postcode_concordance(&a.postcode, query_postcodes) == PostcodeConcordance::Exact)
            .map(|a| (a.lat, a.lon))
            .collect()
    };
    let mut best_exact_snap: Option<SingleAnchorSnap<'a>> = None;
    let mut best_any_snap: Option<SingleAnchorSnap<'a>> = None;
    for only_matching_pc in [true, false] {
        if !only_matching_pc {
            if let Some((pc_unit_t, sub_t, _, _, d, exact, ipc)) = best_exact {
                let is_same_prefix_exact = pc_unit_t < 3
                    || postcode_concordance(&exact.postcode, query_postcodes)
                        == PostcodeConcordance::SamePrefix;
                if is_same_prefix_exact && (anchor_center.is_none() || d <= 5_000.0) {
                    return Some(exact_house_hit(exact, sub_t, ipc));
                }
            }
        }
        if only_matching_pc && exact_pc_pts.is_empty() {
            continue;
        }
        let snap_slot = if only_matching_pc {
            &mut best_exact_snap
        } else {
            &mut best_any_snap
        };
        let interp_ctx = PooledInterpCtx {
            segs,
            addrs,
            query_postcodes,
            exact_pc_pts: &exact_pc_pts,
            anchor_center,
            fine_unit_center,
            best_exact_is_none: best_exact.is_none(),
            best_range,
        };
        for cand in hn_cands {
            if let Some(hit) = try_pooled_interp_for_cand(&interp_ctx, cand, only_matching_pc, snap_slot) {
                return Some(hit);
            }
        }
        // Any `Exact`/`Unknown`-postcode rooftop already returned at line 991, so any remaining
        // `best_exact` is `SamePrefix`/`Conflict`. If a multi-postcode street has a same-block
        // (`delta <= 10`) rooftop anchor inside the EXACT query postcode, prefer it over jumping
        // kilometers away into a different postcode.
        if only_matching_pc {
            if let Some((delta, _, la, lo, pc, _)) = best_exact_snap {
                if delta <= 10
                    && !pc.is_empty()
                    && postcode_concordance(pc, query_postcodes) == PostcodeConcordance::Exact
                {
                    return Some(HouseHit::Interpolated {
                        lat: la,
                        lon: lo,
                        postcode: Some(pc.to_string()),
                        is_single_anchor: false,
                    });
                }
            }
        }
    }

    // Single-anchor fallback (strictly after Pass 1 & Pass 2 bracket interpolation/extrapolation).
    let mut wide_endpoint_snap: Option<(f64, f64)> = None;
    for (snap_opt, is_exact_pc_pass) in [(best_exact_snap, true), (best_any_snap, false)] {
        if let Some((delta, d_anc, la, lo, pc, target_num)) = snap_opt {
            let max_interp_delta = if target_num >= 100 { 120 } else { 40 };
            if delta <= max_interp_delta {
                return Some(HouseHit::Interpolated {
                    lat: la,
                    lon: lo,
                    postcode: (!pc.is_empty()).then(|| pc.to_string()),
                    is_single_anchor: delta > 20,
                });
            }
            if is_exact_pc_pass
                && wide_endpoint_snap.is_none()
                && target_num >= 1_000
                && delta <= 500
                && !pc.is_empty()
                && postcode_concordance(pc, query_postcodes) == PostcodeConcordance::Exact
                && (anchor_center.is_none() || d_anc <= 6_000.0)
            {
                wide_endpoint_snap = Some((la, lo));
            }
        }
    }

    // 3. SamePrefix exact rooftop/ranged parcel -> wide endpoint -> street snap fallbacks.
    if let Some((_, sub_t, _, _, d, exact, ipc)) = best_exact {
        let pc_conc = postcode_concordance(&exact.postcode, query_postcodes);
        if pc_conc != PostcodeConcordance::Conflict && (anchor_center.is_none() || d <= 8_000.0) {
            return Some(exact_house_hit(exact, sub_t, ipc));
        }
    }
    if let Some((tier, rspan, _, d, ranged)) = best_range {
        let pc_conc = postcode_concordance(&ranged.postcode, query_postcodes);
        if tier < 3
            && rspan <= 6
            && pc_conc != PostcodeConcordance::Conflict
            && (anchor_center.is_none() || d <= 5_000.0)
        {
            return Some(HouseHit::RangedParcel(ranged));
        }
    }
    if let Some((la, lo)) = wide_endpoint_snap {
        return Some(HouseHit::StreetSnap { lat: la, lon: lo });
    }
    if !segs.is_empty() {
        let pc_snap = snap_addrs_to_postcode(addrs, query_postcodes);
        let max_snap_d = if pc_snap.is_some() { 12_000.0 } else { 2_500.0 };
        let (lat, lon) =
            pc_snap.unwrap_or_else(|| snap_street_to_anchor(segs, anchor_center, fine_unit_center));
        if anchor_center.is_none_or(|(ala, alo)| haversine_meters(ala, alo, lat, lon) <= max_snap_d) {
            if fine_unit_center.is_none() {
                if let Some((_, sub_t, _, _, d_ex, exact, ipc)) = best_exact {
                    let near_pc_seg = pc_snap.is_none_or(|(pla, plo)| {
                        haversine_meters(exact.lat, exact.lon, pla, plo) <= 2_500.0
                    });
                    if sub_t == 0 && anchor_center.is_some() && d_ex <= 3_500.0 && near_pc_seg {
                        return Some(exact_house_hit(exact, sub_t, ipc));
                    }
                }
            }
            return Some(HouseHit::StreetSnap { lat, lon });
        }
    }
    if let Some((_, sub_t, _, _, _, exact, ipc)) = best_exact {
        return Some(exact_house_hit(exact, sub_t, ipc));
    }
    if !segs.is_empty() {
        let (lat, lon) = snap_addrs_to_postcode(addrs, query_postcodes)
            .unwrap_or_else(|| snap_street_to_anchor(segs, anchor_center, fine_unit_center));
        return Some(HouseHit::StreetSnap { lat, lon });
    }
    None
}

pub(super) fn snap_street_to_anchor(
    segs: &[&TxgEntity],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> (f64, f64) {
    // For fine unit postcodes (UK/CA/NL ~50-150 m): project onto street if within 150 m,
    // otherwise snap straight to the unit postcode centroid (within 5 km)!
    if let Some((fla, flo)) = fine_unit_center {
        if let Some((d, pt)) = closest_point_on_segs(fla, flo, segs, true) {
            if d <= 150.0 {
                return pt;
            }
            if d <= 5_000.0 {
                return (fla, flo);
            }
        }
    }

    if let Some((ala, alo)) = anchor_center {
        let best_seg = segs
            .iter()
            .copied()
            .min_by(|a, b| {
                haversine_meters(ala, alo, a.lat, a.lon)
                    .total_cmp(&haversine_meters(ala, alo, b.lat, b.lon))
            })
            .unwrap_or(segs[0]);
        let seg_mid = if !best_seg.polyline.is_empty() {
            best_seg.polyline[best_seg.polyline.len() / 2]
        } else {
            (best_seg.lat, best_seg.lon)
        };
        if let Some((d, pt)) = closest_point_on_segs(ala, alo, segs, true) {
            let d_mid = haversine_meters(seg_mid.0, seg_mid.1, pt.0, pt.1);
            if (d <= 600.0 && d_mid > 450.0)
                || (d <= 2_500.0 && d_mid > 1_100.0)
                || (d <= 6_000.0 && d_mid > 3_500.0)
            {
                return pt;
            }
        }
        return seg_mid;
    }
    let st = segs[0];
    if !st.polyline.is_empty() {
        st.polyline[st.polyline.len() / 2]
    } else {
        (st.lat, st.lon)
    }
}

/// When a street query has no matched house number (or falls back to `StreetSnap`) AND the query
/// specifies a postal code, snap to the spatial median of the street's `ADDR` points that literally
/// carry the exact requested postcode — pinpointing long multi-postcode boulevards cleanly!
pub(super) fn snap_addrs_to_postcode(
    addrs: &[&TxgAddr],
    query_postcodes: &[String],
) -> Option<(f64, f64)> {
    if query_postcodes.is_empty() || addrs.is_empty() {
        return None;
    }
    let rooftop_pts: Vec<(f64, f64)> = addrs
        .iter()
        .filter(|a| {
            !a.is_range_anchor
                && !a.postcode.is_empty()
                && postcode_concordance(&a.postcode, query_postcodes) == PostcodeConcordance::Exact
        })
        .map(|a| (a.lat, a.lon))
        .collect();
    let pts: Vec<(f64, f64)> = if !rooftop_pts.is_empty() {
        rooftop_pts
    } else {
        addrs
            .iter()
            .filter(|a| {
                !a.postcode.is_empty()
                    && postcode_concordance(&a.postcode, query_postcodes)
                        == PostcodeConcordance::Exact
            })
            .map(|a| (a.lat, a.lon))
            .collect()
    };
    if pts.is_empty() {
        return None;
    }
    if pts.len() == 1 {
        return Some(pts[0]);
    }
    let mut lats: Vec<f64> = pts.iter().map(|p| p.0).collect();
    let mut lons: Vec<f64> = pts.iter().map(|p| p.1).collect();
    lats.sort_by(|a, b| a.total_cmp(b));
    lons.sort_by(|a, b| a.total_cmp(b));
    let mla = lats[lats.len() / 2];
    let mlo = lons[lons.len() / 2];
    pts.into_iter().min_by(|a, b| {
        haversine_meters(a.0, a.1, mla, mlo).total_cmp(&haversine_meters(b.0, b.1, mla, mlo))
    })
}

/// Unconditional polyline projection onto a tight viewport focus point (used by typeahead autocomplete).
pub(super) fn snap_street_to_focus(
    segs: &[&TxgEntity],
    focus_pt: Option<(f64, f64)>,
) -> (f64, f64) {
    if let Some((ala, alo)) = focus_pt {
        if let Some((d, pt)) = closest_point_on_segs(ala, alo, segs, false) {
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

#[inline]
fn offset_point_along_normal(q_lat: f64, q_lon: f64, nx: f64, ny: f64, perp_m: f64) -> (f64, f64) {
    let m_per_deg_lat = 111_132.95;
    let m_per_deg_lon = 111_319.49 * q_lat.to_radians().cos().abs().max(0.2);
    (
        q_lat + (perp_m * ny) / m_per_deg_lat,
        q_lon + (perp_m * nx) / m_per_deg_lon,
    )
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
            if d1 > 200.0 || d2 > 200.0 || (chord_m > 5.0 && (s2 - s1).abs() < 0.5 * chord_m) {
                continue;
            }
            let target_s = s1 + t * (s2 - s1);
            if let Some((q_lat, q_lon, nx, ny)) = point_at_arc_length_slice(poly, target_s) {
                let perp_t = ((1.0 - t) * perp1 + t * perp2).clamp(-80.0, 80.0);
                let out_pt = offset_point_along_normal(q_lat, q_lon, nx, ny, perp_t);
                let cost = d1 + d2;
                if best.is_none_or(|(bc, _)| cost < bc) {
                    best = Some((cost, out_pt));
                }
            }
        }
    }
    best.map(|(_, pt)| pt)
}

/// Arc-length endpoint extrapolation along curved street polylines: projects `p_ref` and `p_end`
/// onto the road polyline and walks `eff_frac * (s_end - s_ref)` past `s_end` along the road's
/// actual curvature instead of shooting off along a straight tangent chord.
fn extrapolate_along_txg_polylines(
    segs: &[&TxgEntity],
    p_ref: (f64, f64),
    p_end: (f64, f64),
    eff_frac: f64,
) -> Option<(f64, f64)> {
    let chord_m = haversine_meters(p_ref.0, p_ref.1, p_end.0, p_end.1);
    if chord_m < 10.0 {
        return None;
    }
    let mut best: Option<(f64, (f64, f64))> = None;
    for st in segs {
        for poly in st.polyline_segments() {
            if poly.len() < 2 {
                continue;
            }
            let Some((s_ref, d_ref, _)) = project_point_on_slice(poly, p_ref) else {
                continue;
            };
            let Some((s_end, d_end, perp_end)) = project_point_on_slice(poly, p_end) else {
                continue;
            };
            let ds = s_end - s_ref;
            if d_ref > 200.0 || d_end > 200.0 || ds.abs() < 0.5 * chord_m {
                continue;
            }
            let total_s: f64 = poly
                .windows(2)
                .map(|w| haversine_meters(w[0].0, w[0].1, w[1].0, w[1].1))
                .sum();
            let remaining = if ds > 0.0 { total_s - s_end } else { s_end };
            if remaining < 20.0 {
                continue;
            }
            let target_s = (s_end + eff_frac * ds).clamp(0.0, total_s);
            if let Some((q_lat, q_lon, nx, ny)) = point_at_arc_length_slice(poly, target_s) {
                let out_pt =
                    offset_point_along_normal(q_lat, q_lon, nx, ny, perp_end.clamp(-60.0, 60.0));
                let cost = d_ref + d_end;
                if best.is_none_or(|(bc, _)| cost < bc) {
                    best = Some((cost, out_pt));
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
    let try_side = |slice: &[&(i64, f64, f64, &str)], from_high_end: bool| -> Option<(f64, f64, Option<String>)> {
        if slice.len() < 2 {
            return None;
        }
        let (end, ref_pt) = if from_high_end {
            (slice[slice.len() - 1], slice[slice.len().saturating_sub(8)])
        } else {
            (slice[0], slice[slice.len().min(8) - 1])
        };
        let delta = if from_high_end { target - end.0 } else { end.0 - target };
        let span = (end.0 - ref_pt.0).abs();
        if delta <= 0 || delta > max_delta || span <= 0 || span > 4_000 {
            return None;
        }
        let step_dist = haversine_meters(ref_pt.1, ref_pt.2, end.1, end.2);
        let frac = (delta as f64) / (span as f64);
        let extrap_m = step_dist * frac;
        if !(extrap_m <= 750.0 || (extrap_m <= 1_500.0 && delta <= total_span / 4)) {
            return None;
        }
        let eff_frac = if extrap_m > 600.0 { frac * (600.0 / extrap_m) } else { frac };
        let (la, lo) = extrapolate_along_txg_polylines(segs, (ref_pt.1, ref_pt.2), (end.1, end.2), eff_frac)
            .unwrap_or_else(|| {
                snap_if_close(
                    end.1 + eff_frac * (end.1 - ref_pt.1),
                    end.2 + eff_frac * (end.2 - ref_pt.2),
                )
            });
        Some((la, lo, (!end.3.is_empty()).then(|| end.3.to_string())))
    };
    if pos == 0 {
        return try_side(cleaned, false);
    }
    if pos == cleaned.len() {
        return try_side(cleaned, true);
    }
    if cleaned[pos].0 - cleaned[pos - 1].0 > 2_500 {
        let d_lo = target - cleaned[pos - 1].0;
        let d_hi = cleaned[pos].0 - target;
        if d_lo <= d_hi {
            return try_side(&cleaned[..pos], true).or_else(|| try_side(&cleaned[pos..], false));
        } else {
            return try_side(&cleaned[pos..], false).or_else(|| try_side(&cleaned[..pos], true));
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
) -> Option<(i64, bool, f64, f64, Option<String>)> {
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
                return Some((s_span, false, sla, slo, spc));
            } else {
                return Some((a_span, false, ala, alo, apc));
            }
        }
        (Some((s_span, sla, slo, spc)), None) => return Some((s_span, false, sla, slo, spc)),
        (None, Some((a_span, ala, alo, apc))) => return Some((a_span, false, ala, alo, apc)),
        (None, None) => {}
    }

    find_capped_extrapolation_txg(&same_clean, target, segs)
        .or_else(|| find_capped_extrapolation_txg(&any_clean, target, segs))
        .map(|(la, lo, pc)| (i64::MAX, true, la, lo, pc))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_addr_housenumber_handles_ranges_slashes_lists_and_stems() {
        // Verbatim exact (`0`) beats compound parts (`1`) which beat base-stem (`2`).
        assert_eq!(match_addr_housenumber("12", false, "12", Some(12)), Some(0));
        assert_eq!(match_addr_housenumber("12-14", false, "12", Some(12)), Some(1));
        assert_eq!(match_addr_housenumber("12-14", false, "14", Some(14)), Some(1));
        assert_eq!(match_addr_housenumber("12-16", false, "14", Some(14)), Some(1));
        assert_eq!(match_addr_housenumber("12-16", false, "13", Some(13)), Some(1)); // span <= 4
        assert_eq!(match_addr_housenumber("12-24", false, "13", Some(13)), None); // odd inside wide even range
        assert_eq!(match_addr_housenumber("12/14", false, "12", Some(12)), Some(1));
        assert_eq!(match_addr_housenumber("12/14", false, "14", Some(14)), Some(1));
        assert_eq!(match_addr_housenumber("12/2", false, "12", Some(12)), Some(1));
        assert_eq!(match_addr_housenumber("12;14;16", false, "14", Some(14)), Some(1));
        assert_eq!(match_addr_housenumber("12A", false, "12", Some(12)), Some(2));
        assert_eq!(match_addr_housenumber("12/A", false, "12a", None), Some(0));
        assert_eq!(match_addr_housenumber("12/14", true, "12-14", None), Some(0));
        assert_eq!(match_addr_housenumber("12-14", true, "12-14", None), Some(0));
        assert_eq!(match_addr_housenumber("120", false, "12", Some(12)), None);
    }

    #[test]
    fn resolve_house_pooled_prefers_tight_unknown_bracket_over_distant_single_exact_snap() {
        let mk_addr = |hn: &str, lat: f64, lon: f64, pc: &str| TxgAddr {
            street_hilbert_id: 1,
            hn_key: 0,
            housenumber: hn.to_string(),
            lat,
            lon,
            postcode: pc.to_string(),
            is_parcel: false,
            is_range_anchor: false,
            apn: String::new(),
            locality_override: crate::codec::NO_ADMIN,
            to_hn: 0,
        };
        // Only #320 carries the exact postcode "90210", while #248 and #252 sit right around
        // target #250 with omitted OSM postcode `""`. Bracket interpolation MUST beat single-anchor
        // snapping to #320!
        let a_far = mk_addr("320", 34.0750, -118.4000, "90210");
        let a_lo = mk_addr("248", 34.0700, -118.4000, "");
        let a_hi = mk_addr("252", 34.0704, -118.4000, "");
        let addrs = vec![&a_far, &a_lo, &a_hi];
        let hit = resolve_house_pooled(
            &[],
            &["250".to_string()],
            &addrs,
            &["90210".to_string()],
            Some((34.0702, -118.4000)),
            None,
        );
        match hit {
            Some(HouseHit::Interpolated { lat, lon, .. }) => {
                assert!(
                    (lat - 34.0702).abs() < 1e-4 && (lon - (-118.4000)).abs() < 1e-4,
                    "expected tight bracket around 34.0702, got ({lat}, {lon})"
                );
            }
            _ => panic!("expected tight Interpolated bracket"),
        }
    }

    #[test]
    fn range_anchors_interpolate_cleanly_without_masquerading_as_rooftops() {
        let mk = |hn: &str, lat: f64, lon: f64, pc: &str, is_range: bool| TxgAddr {
            street_hilbert_id: 1,
            hn_key: 0,
            housenumber: hn.to_string(),
            lat,
            lon,
            postcode: pc.to_string(),
            is_parcel: false,
            is_range_anchor: is_range,
            apn: String::new(),
            locality_override: crate::codec::NO_ADMIN,
            to_hn: 0,
        };
        let r_lo = mk("4800", 33.8000, -84.3000, "30071", true);
        let r_hi = mk("4898", 33.8020, -84.3000, "30071", true);
        let addrs = vec![&r_lo, &r_hi];
        // Querying an interior house number interpolates linearly between range endpoints.
        match resolve_house_pooled(&[], &["4849".to_string()], &addrs, &["30071".to_string()], None, None) {
            Some(HouseHit::Interpolated { lat, lon, is_single_anchor, .. }) => {
                assert!(!is_single_anchor);
                assert!((lat - 33.8010).abs() < 1e-4 && (lon - (-84.3000)).abs() < 1e-4);
            }
            other => panic!("expected Interpolated from range anchors, got {:?}", other.is_some()),
        }
        // Querying an exact range endpoint number MUST emit Interpolated, NEVER Rooftop!
        match resolve_house_pooled(&[], &["4800".to_string()], &addrs, &["30071".to_string()], None, None) {
            Some(HouseHit::Interpolated { lat, .. }) => {
                assert!((lat - 33.8000).abs() < 1e-5);
            }
            _ => panic!("range endpoint must never masquerade as Rooftop"),
        }
        // A tight TIGER block bracket [4800..4898] MUST beat a wide 2,000-number sparse rooftop
        // gap [3000..5500] whose linear midpoint is offset from the true block!
        let sp_lo = mk("3000", 33.7800, -84.3000, "30071", false);
        let sp_hi = mk("5500", 33.8150, -84.3000, "30071", false);
        let mixed = vec![&sp_lo, &r_lo, &r_hi, &sp_hi];
        match resolve_house_pooled(&[], &["4849".to_string()], &mixed, &["30071".to_string()], None, None) {
            Some(HouseHit::Interpolated { lat, .. }) => {
                assert!(
                    (lat - 33.8010).abs() < 1e-4,
                    "expected tight TIGER block bracket (~33.8010), got {lat}"
                );
            }
            _ => panic!("expected tight TIGER block bracket over wide sparse rooftop gap"),
        }
    }

    #[test]
    fn parse_leading_digits_handles_alphanumeric_empty_and_unicode() {
        assert_eq!(parse_leading_digits::<u32>(""), None);
        assert_eq!(parse_leading_digits::<u32>("abc"), None);
        assert_eq!(parse_leading_digits::<u32>("123A"), Some(123));
        assert_eq!(parse_leading_digits::<u32>("42-44"), Some(42));
        assert_eq!(parse_leading_digits::<i64>("7号"), Some(7));
        assert_eq!(parse_leading_digits::<u32>("99999999999999999"), None);
    }
}
