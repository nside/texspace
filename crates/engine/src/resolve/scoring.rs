//! Candidate scoring, GBDT feature extraction, match-level classification, and grounding guard.

use std::collections::{HashMap, HashSet};

use texspace_index::HouseMatchKind;
use texspace_ingest::Layer;
use texspace_spatial::haversine_meters;
use texspace_text::{
    is_house_number_prefix, is_stopword, is_unit_designator, is_zip_plus4_extension,
    normalize_attribute,
};

use super::select::{attr_has_street_suffix, is_trailing_admin_qualifier};
use super::SearchResult;
use crate::ranker::RankFeatures;
use crate::search::Amr;
use crate::RankingProfile;

pub(crate) fn house_kind_priority(kind: HouseMatchKind) -> u8 {
    match kind {
        HouseMatchKind::ParcelExact => 3,
        HouseMatchKind::AddressExact => 2,
        HouseMatchKind::StreetInterpolated => 1,
    }
}

pub(crate) fn avg_text_score(amr_indices: &[usize], amrs: &[Amr]) -> f64 {
    if amr_indices.is_empty() {
        return 0.0;
    }
    let sum: f64 = amr_indices.iter().map(|&i| amrs[i].text_score).sum();
    sum / (amr_indices.len() as f64)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_score(
    coverage_ratio: f64,
    avg_text_score: f64,
    specificity: f64,
    popularity: f64,
    focus_area_sr: f64,
    addr_boost: f64,
    intersection_boost: f64,
    focus_point: Option<(f64, f64)>,
    result_lat_lon: (f64, f64),
) -> f64 {
    // Spatial compactness bonus: tighter focus -> stronger spatial coherence.
    let compactness = (1.0 / focus_area_sr.max(1e-11).sqrt()).ln().clamp(0.0, 12.0) / 12.0;

    let focus_bias = match focus_point {
        Some((fla, flo)) => {
            let dist_km = haversine_meters(fla, flo, result_lat_lon.0, result_lat_lon.1) / 1000.0;
            // Multi-scale proximity curve: sharp ultra-local viewport bonus (5 km half-distance)
            // + metro decay (25 km) + regional ordering (400 km) so local chains/neighborhoods
            // (`"Starbucks"`, `"Chinatown"`, `"Main Street"`) win inside the viewport without
            // overriding explicit multi-token distant queries.
            1.10 / (1.0 + dist_km / 5.0)
                + 0.85 / (1.0 + dist_km / 25.0)
                + 0.65 / (1.0 + dist_km / 400.0)
        }
        None => 0.0,
    };

    coverage_ratio * 5.0
        + avg_text_score * 2.0
        + specificity * 0.9
        + popularity * 0.7
        + compactness * 0.5
        + addr_boost
        + intersection_boost
        + focus_bias
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_rank_features(
    covered_tokens: f64,
    meaningful_token_count: f64,
    amr_indices: &[usize],
    amrs: &[Amr],
    extra_sim: Option<f64>,
    specificity: f64,
    popularity: f64,
    focus_area_sr: f64,
    house_kind: Option<HouseMatchKind>,
    building_snapped: bool,
    is_intersection: bool,
    is_rescued: bool,
    dir_adj: f64,
    dropped_zip: bool,
    is_overture: bool,
    focus_point: Option<(f64, f64)>,
    result_lat_lon: (f64, f64),
    has_unmapped_hn: bool,
) -> RankFeatures {
    let mut sum_text = 0.0f64;
    let mut min_text = 1.0f64;
    let mut exact_cnt = 0usize;
    let mut total_amrs = amr_indices.len();
    for &i in amr_indices {
        let s = amrs[i].text_score;
        sum_text += s;
        if s < min_text {
            min_text = s;
        }
        if amrs[i].exact {
            exact_cnt += 1;
        }
    }
    if let Some(es) = extra_sim {
        sum_text += es;
        if es < min_text {
            min_text = es;
        }
        total_amrs += 1;
    }
    let avg_text = if total_amrs > 0 {
        sum_text / (total_amrs as f64)
    } else {
        0.0
    };
    let exact_ratio = if total_amrs > 0 {
        (exact_cnt as f64) / (total_amrs as f64)
    } else {
        0.0
    };
    let compactness = (1.0 / focus_area_sr.max(1e-11).sqrt()).ln().clamp(0.0, 12.0) / 12.0;
    let focus_bias = match focus_point {
        Some((fla, flo)) => {
            let dist_km = haversine_meters(fla, flo, result_lat_lon.0, result_lat_lon.1) / 1000.0;
            0.8 / (1.0 + dist_km / 25.0)
        }
        None => 0.0,
    };
    let dir_concordance = if dir_adj > 0.2 {
        1.0
    } else if dir_adj < -0.5 {
        -1.0
    } else {
        0.0
    };
    RankFeatures {
        coverage_ratio: (covered_tokens / meaningful_token_count.max(1.0)).clamp(0.0, 1.0) as f32,
        uncovered_tokens: (meaningful_token_count - covered_tokens).max(0.0) as f32,
        avg_text_score: avg_text as f32,
        min_text_score: min_text as f32,
        exact_amr_ratio: exact_ratio as f32,
        num_amrs: total_amrs as f32,
        specificity: specificity as f32,
        popularity: popularity.clamp(0.0, 1.0) as f32,
        compactness: compactness as f32,
        is_parcel: if house_kind == Some(HouseMatchKind::ParcelExact) { 1.0 } else { 0.0 },
        is_exact_address: if house_kind == Some(HouseMatchKind::AddressExact) { 1.0 } else { 0.0 },
        is_interpolated: if house_kind == Some(HouseMatchKind::StreetInterpolated) { 1.0 } else { 0.0 },
        is_building_snapped: if building_snapped { 1.0 } else { 0.0 },
        is_intersection: if is_intersection { 1.0 } else { 0.0 },
        is_rescued: if is_rescued { 1.0 } else { 0.0 },
        dir_concordance,
        dropped_zip: if dropped_zip { 1.0 } else { 0.0 },
        is_overture: if is_overture { 1.0 } else { 0.0 },
        focus_bias: focus_bias as f32,
        has_unmapped_hn: if has_unmapped_hn { 1.0 } else { 0.0 },
    }
}


pub(crate) fn is_container_layer(layer: Layer) -> bool {
    matches!(
        layer,
        Layer::Country
            | Layer::Region
            | Layer::County
            | Layer::Locality
            | Layer::Macrohood
            | Layer::PostalCode
    )
}

/// Classify explicit granularity and fallback status for agents & downstream consumers.
pub(crate) fn classify_match_level(
    layer: Layer,
    house_kind: Option<HouseMatchKind>,
    building_snapped: bool,
    is_intersection: bool,
    has_unmatched: bool,
) -> String {
    if is_intersection {
        return "intersection".to_string();
    }
    if let Some(kind) = house_kind {
        return match kind {
            HouseMatchKind::ParcelExact => "parcel".to_string(),
            HouseMatchKind::AddressExact => "rooftop".to_string(),
            HouseMatchKind::StreetInterpolated => {
                if building_snapped {
                    "interpolated_building".to_string()
                } else {
                    "interpolated".to_string()
                }
            }
        };
    }
    match layer {
        Layer::Parcel => "parcel".to_string(),
        Layer::Address => "rooftop".to_string(),
        Layer::Campus | Layer::Landmark | Layer::Venue => "poi".to_string(),
        Layer::Street => "street".to_string(),
        Layer::Neighbourhood | Layer::Macrohood | Layer::Microhood => "neighbourhood".to_string(),
        Layer::PostalCode => {
            if has_unmatched {
                "fallback_postalcode".to_string()
            } else {
                "postalcode".to_string()
            }
        }
        Layer::Locality => {
            if has_unmatched {
                "fallback_locality".to_string()
            } else {
                "locality".to_string()
            }
        }
        Layer::County | Layer::Region | Layer::Country => {
            if has_unmatched {
                "fallback_region".to_string()
            } else {
                "region".to_string()
            }
        }
    }
}

/// Partition query tokens into `(matched_tokens, unmatched_tokens, conflicting_tokens)`.
pub(crate) fn compute_token_diagnostics(
    tokens: &[String],
    covered_mask: u64,
    exact_amr_token_mask: u64,
    unit_mask: u64,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut matched = Vec::new();
    let mut unmatched = Vec::new();
    let mut conflicting = Vec::new();
    let mut skip_unit_val = false;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) != 0 {
            skip_unit_val = false;
            continue;
        }
        let is_cov = idx < 64 && (covered_mask & (1u64 << idx)) != 0;
        if is_cov {
            matched.push(tok.clone());
            skip_unit_val = false;
            continue;
        }
        if skip_unit_val {
            skip_unit_val = false;
            continue;
        }
        if is_unit_designator(tok) {
            skip_unit_val = true;
            continue;
        }
        if is_stopword(tok)
            || is_house_number_prefix(tokens, idx)
            || is_zip_plus4_extension(tokens, idx)
            || is_trailing_admin_qualifier(tokens, idx, covered_mask)
        {
            continue;
        }
        unmatched.push(tok.clone());
        if idx < 64 && (exact_amr_token_mask & (1u64 << idx)) != 0 {
            conflicting.push(tok.clone());
        }
    }
    (matched, unmatched, conflicting)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn profile_score_adjustment(
    profile: RankingProfile,
    layer: Layer,
    house_kind: Option<HouseMatchKind>,
    building_snapped: bool,
    is_intersection: bool,
    has_apn: bool,
    popularity: f64,
    dir_adj: f64,
    coverage_ratio: f64,
    has_unmapped_hn: bool,
) -> f64 {
    match profile {
        RankingProfile::Balanced => 0.0,
        RankingProfile::Delivery => match house_kind {
            Some(HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact) => 0.85,
            Some(HouseMatchKind::StreetInterpolated) => {
                if building_snapped {
                    0.45
                } else {
                    0.10
                }
            }
            None => {
                if has_unmapped_hn && (is_container_layer(layer) || layer == Layer::Street) {
                    -1.40
                } else {
                    0.0
                }
            }
        },
        RankingProfile::RealEstate => {
            if layer == Layer::Parcel || has_apn {
                1.25
            } else if house_kind == Some(HouseMatchKind::AddressExact) {
                0.40
            } else if matches!(layer, Layer::Venue | Layer::Landmark) {
                -0.30
            } else {
                0.0
            }
        }
        RankingProfile::Consumer => match layer {
            Layer::Campus | Layer::Landmark | Layer::Venue => 0.55 + 0.65 * popularity,
            Layer::Locality | Layer::Neighbourhood | Layer::Macrohood | Layer::Microhood => {
                0.35 + 0.50 * popularity
            }
            _ => 0.0,
        },
        RankingProfile::Emergency => {
            if is_intersection {
                1.10
            } else if matches!(
                house_kind,
                Some(HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact)
            ) {
                0.90 + if dir_adj > 0.2 { 0.45 } else { 0.0 }
            } else if house_kind == Some(HouseMatchKind::StreetInterpolated) {
                0.35
            } else if coverage_ratio < 0.70 && is_container_layer(layer) {
                -1.20
            } else {
                0.0
            }
        }
    }
}


/// Score adjustment for rooftop/address postcode concordance against query postcodes.
pub(crate) fn postcode_concordance_adjust(stored_pc: &str, query_postcodes: &[String]) -> f64 {
    if query_postcodes.is_empty() || stored_pc.is_empty() {
        return 0.0;
    }
    let compact = texspace_text::compact_postcode(stored_pc);
    if compact.len() < 4 {
        return 0.0;
    }
    let matched = query_postcodes.iter().any(|p| {
        compact == *p
            || (p.len() == 5 && compact.len() > 5 && compact.starts_with(p.as_str()))
            || (compact.len() == 5 && p.len() > 5 && p.starts_with(compact.as_str()))
    });
    if matched {
        return 1.45;
    }
    let same_postal_zone = query_postcodes.iter().any(|p| {
        compact.len() >= 5 && p.len() >= 5 && compact[..3] == p[..3]
    });
    if same_postal_zone { -0.35 } else { -1.50 }
}

/// Intra-shard grounded-locality guard run BEFORE `limit` truncation so single-shard queries and
/// `limit=1` calls never let an ungrounded remote street (`292 High Street South, East Ham`, 20 km
/// from Croydon/Surrey, or `8 Via 24 Maggio, Molinella`, 131 km from Fidenza/43036) beat the true
/// city/postcode inside the same shard.
pub(super) fn apply_intra_shard_grounding_guard(results: &mut [SearchResult]) {
    let mut grounded_local: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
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
    for r in results.iter() {
        if r.confidence < 0.25 {
            continue;
        }
        if matches!(r.layer, Layer::Locality | Layer::Macrohood | Layer::PostalCode) {
            for t in &r.matched_tokens {
                let is_exact = r
                    .matched_attributes
                    .iter()
                    .any(|a| a.split_whitespace().any(|w| w == t));
                if !is_exact || is_broad_attr(t) {
                    continue;
                }
                if (t.chars().count() >= 4 && !t.bytes().any(|b| b.is_ascii_digit()))
                    || (t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit()))
                    || texspace_text::is_international_postal_token(t)
                {
                    grounded_local
                        .entry(t.clone())
                        .or_default()
                        .push((r.lat, r.lon));
                }
            }
        } else if r.matched_attributes.len() >= 2
            && matches!(
                r.layer,
                Layer::Street | Layer::Address | Layer::Parcel | Layer::Venue | Layer::Landmark
            )
        {
            let pnorm = normalize_attribute(&r.name);
            for a in &r.matched_attributes {
                if is_broad_attr(a) || *a == pnorm || attr_has_street_suffix(a) {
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
            r.layer,
            Layer::Address
                | Layer::Parcel
                | Layer::Street
                | Layer::Venue
                | Layer::Landmark
                | Layer::Campus
                | Layer::Locality
                | Layer::Macrohood
        ) {
            continue;
        }
        let unique_specific: HashSet<&str> = r
            .matched_attributes
            .iter()
            .map(String::as_str)
            .filter(|a| !is_broad_attr(a))
            .collect();
        let dropped_15 = r
            .unmatched_tokens
            .iter()
            .filter(|u| far_drop(r.lat, r.lon, u, 15_000.0))
            .count();
        let dropped_35 = r
            .unmatched_tokens
            .iter()
            .filter(|u| far_drop(r.lat, r.lon, u, 35_000.0))
            .count();
        if unique_specific.len() <= 1 {
            if dropped_15 >= 2 || dropped_35 >= 1 {
                let cnt = dropped_15.max(dropped_35) as f64;
                r.score -= (3.2 + 0.8 * cnt).min(5.5);
            }
        } else if dropped_35 >= 2 {
            // Multi-attribute remote hit (e.g. Region + Street like `Torino, Piemonte` dropping
            // BOTH `Biella` AND `13900` > 35 km away).
            r.score -= (3.2 + 0.8 * (dropped_35 as f64)).min(5.5);
        }
    }
}

