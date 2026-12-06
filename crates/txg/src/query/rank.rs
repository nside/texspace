//! Unified, transparent candidate scoring, postcode concordance, house-hit unpacking, and deduplication.

use texspace_spatial::haversine_meters;
use texspace_text::{normalize_attribute, score_and_calibrate, RankFeatures};
use texspace_text::query_parse::*;

use crate::codec::NO_ADMIN;
use crate::format::*;
use super::house::{HouseHit, snap_street_to_anchor};
use super::types::*;

/// Unpacked result of resolving a house number on a street segment pool.
pub(super) struct ResolvedHouse {
    pub lat: f64,
    pub lon: f64,
    pub match_level: &'static str,
    pub layer: &'static str,
    pub apn: Option<String>,
    pub postcode: Option<String>,
    pub locality_override: u32,
    pub precision_boost: f64,
}

/// Unpack a `HouseHit` (or bare street fallback) into uniform coordinates, metadata, and precision boost.
pub(super) fn unpack_house_hit(
    resolved: Option<HouseHit<'_>>,
    segs: &[&TxgEntity],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
    is_rescued: bool,
    allow_street_snap_as_interp: bool,
) -> ResolvedHouse {
    match resolved {
        Some(HouseHit::Parcel(a)) => ResolvedHouse {
            lat: a.lat,
            lon: a.lon,
            match_level: "parcel",
            layer: "parcel",
            apn: (!a.apn.is_empty()).then(|| a.apn.clone()),
            postcode: (!a.postcode.is_empty()).then(|| a.postcode.clone()),
            locality_override: a.locality_override,
            precision_boost: 4.6,
        },
        Some(HouseHit::Rooftop(a)) => ResolvedHouse {
            lat: a.lat,
            lon: a.lon,
            match_level: "rooftop",
            layer: "address",
            apn: None,
            postcode: (!a.postcode.is_empty()).then(|| a.postcode.clone()),
            locality_override: a.locality_override,
            precision_boost: 4.2,
        },
        Some(HouseHit::Interpolated { lat, lon, postcode }) => ResolvedHouse {
            lat,
            lon,
            match_level: "interpolated",
            layer: "address",
            apn: None,
            postcode,
            locality_override: NO_ADMIN,
            precision_boost: if is_rescued { 2.4 } else { 2.7 },
        },
        Some(HouseHit::StreetSnap { lat, lon }) if allow_street_snap_as_interp => ResolvedHouse {
            lat,
            lon,
            match_level: "interpolated",
            layer: "address",
            apn: None,
            postcode: None,
            locality_override: NO_ADMIN,
            precision_boost: if is_rescued { 0.7 } else { 0.9 },
        },
        Some(HouseHit::StreetSnap { lat, lon }) => ResolvedHouse {
            lat,
            lon,
            match_level: "street",
            layer: "street",
            apn: None,
            postcode: None,
            locality_override: NO_ADMIN,
            precision_boost: 0.2,
        },
        None => {
            let (lat, lon) = if is_rescued {
                (segs[0].lat, segs[0].lon)
            } else {
                snap_street_to_anchor(segs, anchor_center, fine_unit_center)
            };
            ResolvedHouse {
                lat,
                lon,
                match_level: "street",
                layer: "street",
                apn: None,
                postcode: None,
                locality_override: NO_ADMIN,
                precision_boost: if is_rescued { 0.4 } else { 0.6 },
            }
        }
    }
}

pub(super) fn postcode_score_adjust(
    addr_pc: Option<&str>,
    comp_pc: Option<&str>,
    query_postcodes: &[String],
) -> f64 {
    match addr_pc
        .or(comp_pc)
        .map(|pc| postcode_concordance(pc, query_postcodes))
        .unwrap_or(PostcodeConcordance::Unknown)
    {
        PostcodeConcordance::Exact => 1.6,
        PostcodeConcordance::SamePrefix => -0.2,
        PostcodeConcordance::Conflict => -2.6,
        PostcodeConcordance::Unknown => 0.0,
    }
}

pub(super) fn fine_unit_proximity_adjust(
    fine_unit_center: Option<(f64, f64)>,
    lat: f64,
    lon: f64,
) -> f64 {
    fine_unit_center
        .map(|(fla, flo)| {
            let dm = haversine_meters(fla, flo, lat, lon);
            if dm > 1_500.0 {
                -4.2
            } else if dm <= 250.0 {
                1.2
            } else {
                0.0
            }
        })
        .unwrap_or(0.0)
}

fn norm_contains_phrase(hay: &str, needle: &str) -> bool {
    if hay == needle {
        return true;
    }
    if needle.len() < 4 || hay.len() <= needle.len() {
        return false;
    }
    hay.match_indices(needle).any(|(pos, _)| {
        let left_ok = pos == 0 || hay.as_bytes()[pos - 1] == b' ';
        let end = pos + needle.len();
        let right_ok = end == hay.len() || hay.as_bytes()[end] == b' ';
        left_ok && right_ok
    })
}

pub(super) fn admin_agreement_bonus(matched: &[&TxgEntity], comps: &TxgComponents) -> f64 {
    let comp_norms: Vec<String> = [
        comps.neighbourhood.as_deref(),
        comps.locality.as_deref(),
        comps.county.as_deref(),
        comps.region.as_deref(),
        comps.postcode.as_deref(),
        comps.country.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(normalize_attribute)
    .filter(|s| !s.is_empty())
    .collect();
    if comp_norms.is_empty() {
        return 0.0;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut bonus = 0.0;
    for e in matched {
        if !matches!(
            e.layer,
            LAYER_COUNTRY..=LAYER_MACROHOOD | LAYER_POSTALCODE
        ) {
            continue;
        }
        let en = normalize_attribute(&e.name);
        if en.is_empty() || seen.iter().any(|x| x == &en) {
            continue;
        }
        let agrees = comp_norms
            .iter()
            .any(|v| norm_contains_phrase(v, &en) || norm_contains_phrase(&en, v));
        if agrees {
            seen.push(en);
            bonus += 1.3;
            if bonus >= 2.6 {
                return 2.6;
            }
        }
    }
    bonus
}

pub(super) fn anchor_proximity_bonus(
    anchor_center: Option<(f64, f64)>,
    lat: f64,
    lon: f64,
    max_bonus: f64,
    half_km: f64,
) -> f64 {
    anchor_center
        .map(|(ala, alo)| {
            let d_km = haversine_meters(ala, alo, lat, lon) / 1000.0;
            max_bonus / (1.0 + d_km / half_km)
        })
        .unwrap_or(0.0)
}

pub(super) fn collect_conflicting_tokens(
    tokens: &[String],
    covered_mask: u64,
    unit_mask: u64,
) -> Vec<String> {
    // Ignore duplicate occurrences of a token already covered elsewhere in the query (common in
    // Schema.org web strings like `"Lunenburg, NS B0J2C0 Lunenburg NS B0J2C0"`).
    let covered_toks: Vec<&str> = tokens
        .iter()
        .enumerate()
        .filter(|&(i, _)| i < 64 && (covered_mask & (1u64 << i)) != 0)
        .map(|(_, t)| t.as_str())
        .collect();
    tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            i < 64
                && ((covered_mask | unit_mask) & (1u64 << i)) == 0
                && !covered_toks.contains(&t.as_str())
                && !is_zip_plus4_extension(tokens, i)
                && !is_house_number_prefix(tokens, i)
                && !texspace_text::is_stopword(t)
        })
        .map(|(_, t)| t.clone())
        .collect()
}

/// `texspace_ingest::Source::Overture` discriminant (`5`).
pub(super) const SOURCE_OVERTURE: u8 = 5;

/// Transparent feature inputs for address/entity ranking (shared learned GBDT + calibration).
pub(super) struct ScoreInputs {
    pub coverage: f64,
    pub idf_sum: f64,
    pub compactness: f64,
    pub entity_prior: f64,
    pub precision_boost: f64,
    pub admin_agree: f64,
    pub anchor_bonus: f64,
    pub postcode_adj: f64,
    pub fine_unit_adj: f64,
    pub dir_adj: f64,
    pub avg_text_score: f64,
    pub min_text_score: f64,
    pub exact_amr_ratio: f64,
    pub focus_bias: f64,
    pub dropped_zip_penalty: f64,
    pub conflicting_count: usize,
    pub match_level: &'static str,
    pub specificity: f64,
    pub popularity: f64,
    pub num_amrs: usize,
    pub is_rescued: bool,
    pub is_overture: bool,
    pub has_unmapped_hn: bool,
}

pub(super) fn score_candidate(s: &ScoreInputs) -> (f64, f64) {
    let raw = s.coverage * 5.2
        + (s.idf_sum / 14.0).min(2.5)
        + s.compactness * 0.55
        + s.entity_prior
        + s.precision_boost
        + s.admin_agree
        + s.anchor_bonus
        + s.postcode_adj
        + s.fine_unit_adj
        + s.dir_adj
        + (s.avg_text_score - 1.0) * 1.5
        + s.focus_bias
        - s.dropped_zip_penalty
        - (s.conflicting_count as f64) * 0.40
        - if s.is_overture { 0.25 } else { 0.0 };
    let dir_concordance = if s.dir_adj > 0.2 {
        1.0
    } else if s.dir_adj < -0.5 {
        -1.0
    } else {
        0.0
    };
    let feats = RankFeatures {
        coverage_ratio: s.coverage.clamp(0.0, 1.0) as f32,
        uncovered_tokens: s.conflicting_count as f32,
        avg_text_score: s.avg_text_score as f32,
        min_text_score: s.min_text_score as f32,
        exact_amr_ratio: s.exact_amr_ratio as f32,
        num_amrs: s.num_amrs as f32,
        specificity: s.specificity as f32,
        popularity: s.popularity.clamp(0.0, 1.0) as f32,
        compactness: s.compactness.clamp(0.0, 1.0) as f32,
        is_parcel: if matches!(s.match_level, "parcel" | "parcel_apn") {
            1.0
        } else {
            0.0
        },
        is_exact_address: if s.match_level == "rooftop" { 1.0 } else { 0.0 },
        is_interpolated: if s.match_level == "interpolated" { 1.0 } else { 0.0 },
        is_building_snapped: 0.0,
        is_intersection: if s.match_level == "intersection" { 1.0 } else { 0.0 },
        is_rescued: if s.is_rescued { 1.0 } else { 0.0 },
        dir_concordance,
        dropped_zip: if s.dropped_zip_penalty > 0.0 { 1.0 } else { 0.0 },
        is_overture: if s.is_overture { 1.0 } else { 0.0 },
        // Normalize TXG's multi-scale `[0, 2.60]` focus_bias onto SQLite's GBDT training range `[0, 0.80]`.
        focus_bias: (s.focus_bias * (0.80 / 2.60)).clamp(0.0, 0.80) as f32,
        has_unmapped_hn: if s.has_unmapped_hn { 1.0 } else { 0.0 },
    };
    let (_, cal_conf) = score_and_calibrate(raw, &feats);
    ((raw * 1000.0).round() / 1000.0, cal_conf)
}

/// Specificity weight matching `texspace_ingest::Layer::specificity_weight()` 1:1 for the shared GBDT.
pub(super) fn layer_specificity_weight(layer: u8) -> f64 {
    match layer {
        LAYER_PARCEL => 1.02,
        LAYER_ADDRESS => 1.00,
        LAYER_VENUE => 0.90,
        LAYER_STREET => 0.89,
        LAYER_LANDMARK => 0.87,
        LAYER_CAMPUS => 0.80,
        LAYER_POSTALCODE => 0.75,
        LAYER_MICROHOOD => 0.72,
        LAYER_NEIGHBOURHOOD => 0.70,
        LAYER_MACROHOOD => 0.65,
        LAYER_LOCALITY => 0.60,
        LAYER_COUNTY => 0.45,
        LAYER_REGION => 0.30,
        LAYER_COUNTRY => 0.15,
        _ => 0.50,
    }
}

fn component_richness(c: &Option<TxgComponents>) -> u8 {
    let Some(c) = c else {
        return 0;
    };
    (c.country.is_some() as u8)
        + (c.region.is_some() as u8) * 2
        + (c.locality.is_some() as u8) * 2
        + (c.postcode.is_some() as u8)
        + (c.neighbourhood.is_some() as u8)
}

pub(super) fn dedup_ranked_hits(mut candidates: Vec<TxgHit>, limit: usize) -> Vec<TxgHit> {
    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| component_richness(&b.components).cmp(&component_richness(&a.components)))
    });
    let mut results: Vec<TxgHit> = Vec::with_capacity(limit);
    for c in candidates {
        if let Some(existing) = results.iter_mut().find(|e| {
            e.name.eq_ignore_ascii_case(&c.name)
                && haversine_meters(e.lat, e.lon, c.lat, c.lon) < 150.0
        }) {
            // Merge richer admin hierarchy from overlapping border shards (e.g. `us_ny` supplying
            // `region = New York` when `us_nj` tied on score, or `fr_idf` over `fr_north`).
            if let (Some(ec), Some(cc)) = (existing.components.as_mut(), c.components.as_ref()) {
                let mut changed = false;
                if (existing.score - c.score).abs() <= 0.05
                    && component_richness(&c.components) > component_richness(&Some(ec.clone()))
                {
                    *ec = cc.clone();
                    existing.shard_id = c.shard_id.clone();
                    changed = true;
                } else {
                    if ec.country.is_none() && cc.country.is_some() {
                        ec.country = cc.country.clone();
                        changed = true;
                    }
                    if ec.region.is_none() && cc.region.is_some() {
                        ec.region = cc.region.clone();
                        changed = true;
                    }
                    if ec.county.is_none() && cc.county.is_some() {
                        ec.county = cc.county.clone();
                        changed = true;
                    }
                    if ec.locality.is_none() && cc.locality.is_some() {
                        ec.locality = cc.locality.clone();
                        changed = true;
                    }
                    if ec.neighbourhood.is_none() && cc.neighbourhood.is_some() {
                        ec.neighbourhood = cc.neighbourhood.clone();
                        changed = true;
                    }
                    if ec.postcode.is_none() && cc.postcode.is_some() {
                        ec.postcode = cc.postcode.clone();
                        changed = true;
                    }
                }
                if changed {
                    if existing.postcode.is_none() && ec.postcode.is_some() {
                        existing.postcode = ec.postcode.clone();
                    }
                    existing.label = super::admin::format_address_label(&existing.name, ec);
                }
            }
            if existing.bbox.is_none() && c.bbox.is_some() {
                existing.bbox = c.bbox;
            }
            if existing.geometry.is_none() && c.geometry.is_some() {
                existing.geometry = c.geometry;
            }
            continue;
        }
        if results.len() < limit {
            results.push(c);
        }
    }
    results
}

pub(super) fn layer_specificity_rank(layer: u8) -> u8 {
    match layer {
        LAYER_PARCEL => 12,
        LAYER_ADDRESS => 11,
        LAYER_STREET => 10,
        LAYER_VENUE => 9,
        LAYER_LANDMARK | LAYER_CAMPUS => 8,
        LAYER_POSTALCODE => 7,
        LAYER_MICROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MACROHOOD => 6,
        LAYER_LOCALITY => 5,
        LAYER_COUNTY => 4,
        LAYER_REGION => 3,
        LAYER_COUNTRY => 2,
        _ => 1,
    }
}

pub(super) fn focus_proximity_bias(focus_pt: Option<(f64, f64)>, lat: f64, lon: f64) -> f64 {
    match focus_pt {
        Some((fla, flo)) => {
            let d_km = haversine_meters(fla, flo, lat, lon) / 1000.0;
            1.10 / (1.0 + d_km / 5.0)
                + 0.85 / (1.0 + d_km / 25.0)
                + 0.65 / (1.0 + d_km / 400.0)
        }
        None => 0.0,
    }
}

