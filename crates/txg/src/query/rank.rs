//! Unified, transparent candidate scoring, postcode concordance, house-hit unpacking, and deduplication.

use std::sync::atomic::{AtomicBool, Ordering};

use texspace_spatial::haversine_meters;
use texspace_text::query_parse::*;
use texspace_text::{RankFeatures, normalize_attribute, score_and_calibrate};

use super::house::{HouseHit, snap_street_to_anchor};
use super::types::*;
use crate::codec::NO_ADMIN;
use crate::format::*;

static DUMP_RANK_FEATURES: AtomicBool = AtomicBool::new(false);

pub fn set_dump_rank_features(enabled: bool) {
    DUMP_RANK_FEATURES.store(enabled, Ordering::Relaxed);
}

#[inline]
pub(super) fn dump_rank_features_enabled() -> bool {
    DUMP_RANK_FEATURES.load(Ordering::Relaxed)
}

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

impl ResolvedHouse {
    #[inline]
    pub(super) fn is_exact_point(&self) -> bool {
        matches!(self.match_level, "rooftop" | "parcel")
    }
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
        Some(HouseHit::Parcel(a, sub_t, inherited_pc)) => ResolvedHouse {
            lat: a.lat,
            lon: a.lon,
            match_level: "parcel",
            layer: "parcel",
            apn: (!a.apn.is_empty()).then(|| a.apn.clone()),
            postcode: (!a.postcode.is_empty())
                .then(|| a.postcode.clone())
                .or_else(|| inherited_pc.map(str::to_string)),
            locality_override: a.locality_override,
            precision_boost: if sub_t == 0 { 4.3 } else { 4.15 },
        },
        Some(HouseHit::RangedParcel(a)) => ResolvedHouse {
            lat: a.lat,
            lon: a.lon,
            match_level: "parcel",
            layer: "parcel",
            apn: (!a.apn.is_empty()).then(|| a.apn.clone()),
            postcode: (!a.postcode.is_empty()).then(|| a.postcode.clone()),
            locality_override: a.locality_override,
            precision_boost: 2.75,
        },
        Some(HouseHit::Rooftop(a, sub_t)) => ResolvedHouse {
            lat: a.lat,
            lon: a.lon,
            match_level: "rooftop",
            layer: "address",
            apn: None,
            postcode: (!a.postcode.is_empty()).then(|| a.postcode.clone()),
            locality_override: a.locality_override,
            precision_boost: if sub_t == 0 { 4.2 } else { 4.05 },
        },
        Some(HouseHit::Interpolated { lat, lon, postcode, .. }) => ResolvedHouse {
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
            let (lat, lon) = snap_street_to_anchor(segs, anchor_center, fine_unit_center);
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

pub(super) fn norm_contains_phrase(hay: &str, needle: &str) -> bool {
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
    admin_agreement_bonus_with_sub(matched, comps, None)
}

pub(super) fn admin_agreement_bonus_with_sub(
    matched: &[&TxgEntity],
    comps: &TxgComponents,
    sublocality: Option<&str>,
) -> f64 {
    let mut comp_norms: Vec<String> = Vec::new();
    for raw in [
        comps.neighbourhood.as_deref(),
        sublocality,
        comps.locality.as_deref(),
        comps.county.as_deref(),
        comps.region.as_deref(),
        comps.postcode.as_deref(),
        comps.country.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let n = normalize_attribute(raw);
        if !n.is_empty() && !comp_norms.contains(&n) {
            comp_norms.push(n);
        }
        if texspace_text::has_non_latin_script(raw) {
            for r in texspace_text::romanize_to_latin_variants(raw) {
                let rn = normalize_attribute(&r);
                if !rn.is_empty() && !comp_norms.contains(&rn) {
                    comp_norms.push(rn);
                }
            }
        }
    }
    if comp_norms.is_empty() {
        return 0.0;
    }
    let mut seen: Vec<String> = Vec::new();
    let mut bonus = 0.0;
    for e in matched {
        if !is_container_layer(e.layer) {
            continue;
        }
        let en = normalize_attribute(&e.name);
        if en.is_empty() || seen.iter().any(|x| x == &en) {
            continue;
        }
        let mut agrees = comp_norms
            .iter()
            .any(|v| norm_contains_phrase(v, &en) || norm_contains_phrase(&en, v));
        if !agrees && texspace_text::has_non_latin_script(&e.name) {
            agrees = texspace_text::romanize_to_latin_variants(&e.name)
                .into_iter()
                .map(|r| normalize_attribute(&r))
                .filter(|rn| !rn.is_empty())
                .any(|rn| {
                    comp_norms
                        .iter()
                        .any(|v| norm_contains_phrase(v, &rn) || norm_contains_phrase(&rn, v))
                });
        }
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
#[derive(Default)]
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

pub(super) fn score_candidate_with_features(s: &ScoreInputs) -> (f64, f64, Option<Vec<f32>>) {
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
    let is_addr_level = matches!(
        s.match_level,
        "parcel" | "parcel_apn" | "rooftop" | "interpolated"
    );
    let is_street_or_ix = is_addr_level
        || matches!(s.match_level, "street" | "intersection");
    // In SQLite (`resolve/scoring.rs:142`), `uncovered_tokens == 0` always implies
    // `coverage_ratio == 1.0`. In TXG, `collect_conflicting_tokens` skips repeated query tokens
    // (`"Edinburgh Castle, Edinburgh"`), so restore consistent `1.0` calibration coverage when
    // zero conflicting tokens and zero unmapped house numbers remain.
    let cal_coverage = if s.conflicting_count == 0 && s.coverage >= 0.50 && !s.has_unmapped_hn {
        1.0
    } else {
        s.coverage
    };
    let is_clean_postal_match = s.match_level == "postalcode"
        && !s.has_unmapped_hn
        && s.conflicting_count <= 1
        && cal_coverage >= 0.75
        && raw >= 10.5;
    // Match SQLite's `build_rank_features` GBDT training distribution (`resolve/mod.rs:1291`,
    // `rescue.rs:807`, `resolve/mod.rs:503`): street/address/intersection (and clean postal-code)
    // candidates pass `popularity.max(0.5)` so real streets/postcodes (`txg pop ~0.33..0.36`) are
    // not routed down the GBDT's `popularity <= 0.378` low-confidence POI branch.
    let cal_popularity = if is_street_or_ix || is_clean_postal_match {
        s.popularity.max(0.5)
    } else {
        s.popularity
    };
    // Align TXG's coarsened 48-cell S2 footprint compactness (`txg_export.rs:460`) with SQLite's
    // fine S2 street/place focus compactness in the GBDT training distribution:
    //   1. Any resolved address (`parcel`/`rooftop`/`interpolated`, `avg_text_score >= 0.88`) has
    //      a single-building / single-block true spatial focus (~0.01 km², `compactness >= 0.80`),
    //      not a coarsened multi-km² ATTR cover (`0.52..0.70`, below the GBDT's `0.7492` split).
    //   2. Clean postal-code matches and standalone exact prominent cities/landmarks/campuses
    //      (`popularity >= 0.75`) clamp `s.compactness = 0.5` only for cross-shard ranking parity
    //      (`search.rs:2886,3169`), whereas SQLite passes their true focus compactness to the GBDT.
    let cal_compactness = if is_addr_level && s.avg_text_score >= 0.88 {
        s.compactness.max(0.80)
    } else if is_clean_postal_match
        || (cal_coverage >= 0.99
            && s.conflicting_count == 0
            && s.avg_text_score >= 0.95
            && (s.match_level == "postalcode"
                || (matches!(s.match_level, "locality" | "landmark" | "campus")
                    && s.popularity >= 0.75)))
    {
        s.compactness.max(0.78)
    } else {
        s.compactness
    };
    let feats = RankFeatures {
        coverage_ratio: cal_coverage.clamp(0.0, 1.0) as f32,
        uncovered_tokens: s.conflicting_count as f32,
        avg_text_score: s.avg_text_score as f32,
        min_text_score: s.min_text_score as f32,
        exact_amr_ratio: s.exact_amr_ratio as f32,
        num_amrs: s.num_amrs as f32,
        specificity: s.specificity as f32,
        popularity: cal_popularity.clamp(0.0, 1.0) as f32,
        compactness: cal_compactness.clamp(0.0, 1.0) as f32,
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
    let dumped = dump_rank_features_enabled().then(|| feats.to_array().to_vec());
    ((raw * 1000.0).round() / 1000.0, cal_conf, dumped)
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

fn component_richness(c: Option<&TxgComponents>) -> u8 {
    let Some(c) = c else {
        return 0;
    };
    (c.country.is_some() as u8)
        + (c.region.is_some() as u8) * 2
        + (c.locality.is_some() as u8) * 2
        + (c.postcode.is_some() as u8)
        + (c.neighbourhood.is_some() as u8)
}

/// Backfill missing `country` / `region` on hits from sibling candidates in the same shard that
/// share an identical unambiguous `region`, `county`, or `locality` (and refresh labels).
pub(super) fn backfill_missing_hit_hierarchy(candidates: &mut [TxgHit]) {
    if !candidates.iter().any(|h| {
        h.components
            .as_ref()
            .is_some_and(|c| c.country.is_none() || c.region.is_none())
    }) {
        return;
    }
    let mut reg_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_reg: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_reg: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();

    let record = |map: &mut std::collections::HashMap<(String, String), Option<String>>,
                  sid: &str,
                  k: Option<&str>,
                  v: Option<&str>| {
        let (Some(k), Some(v)) = (k, v) else {
            return;
        };
        let kn = normalize_attribute(k);
        if kn.is_empty() {
            return;
        }
        map.entry((sid.to_string(), kn))
            .and_modify(|cur| {
                if cur.as_deref() != Some(v) {
                    *cur = None;
                }
            })
            .or_insert_with(|| Some(v.to_string()));
    };

    for h in candidates.iter() {
        let Some(ref c) = h.components else {
            continue;
        };
        record(&mut reg_to_ctry, &h.shard_id, c.region.as_deref(), c.country.as_deref());
        record(&mut cnty_to_ctry, &h.shard_id, c.county.as_deref(), c.country.as_deref());
        record(&mut loc_to_ctry, &h.shard_id, c.locality.as_deref(), c.country.as_deref());
        record(&mut cnty_to_reg, &h.shard_id, c.county.as_deref(), c.region.as_deref());
        record(&mut loc_to_reg, &h.shard_id, c.locality.as_deref(), c.region.as_deref());
    }

    let lookup = |map: &std::collections::HashMap<(String, String), Option<String>>,
                  sid: &str,
                  k: Option<&str>|
     -> Option<String> {
        let kn = normalize_attribute(k?);
        if kn.is_empty() {
            return None;
        }
        map.get(&(sid.to_string(), kn)).and_then(|v| v.clone())
    };

    for h in candidates.iter_mut() {
        if matches!(h.layer.as_str(), "country" | "direct") {
            continue;
        }
        let Some(ref mut c) = h.components else {
            continue;
        };
        let mut changed = false;
        if c.region.is_none() && h.layer != "region" {
            if let Some(reg) = lookup(&cnty_to_reg, &h.shard_id, c.county.as_deref())
                .or_else(|| lookup(&loc_to_reg, &h.shard_id, c.locality.as_deref()))
            {
                c.region = Some(reg);
                changed = true;
            }
        }
        if c.country.is_none() {
            if let Some(ctry) = lookup(&reg_to_ctry, &h.shard_id, c.region.as_deref())
                .or_else(|| lookup(&cnty_to_ctry, &h.shard_id, c.county.as_deref()))
                .or_else(|| lookup(&loc_to_ctry, &h.shard_id, c.locality.as_deref()))
            {
                c.country = Some(ctry);
                changed = true;
            }
        }
        if changed {
            c.sync_country_code();
            h.label = super::admin::format_address_label(&h.name, c);
        }
    }
}

pub(super) fn dedup_ranked_hits(mut candidates: Vec<TxgHit>, limit: usize) -> Vec<TxgHit> {
    // Snapshot unambiguous per-shard hierarchy from all candidates before truncation so final
    // hits can backfill missing `country`/`region` without perturbing ranking or tie-breaks.
    let mut reg_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_ctry: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut cnty_to_reg: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let mut loc_to_reg: std::collections::HashMap<(String, String), Option<String>> =
        std::collections::HashMap::new();
    let record = |map: &mut std::collections::HashMap<(String, String), Option<String>>,
                  sid: &str,
                  k: Option<&str>,
                  v: Option<&str>| {
        let (Some(k), Some(v)) = (k, v) else {
            return;
        };
        let kn = normalize_attribute(k);
        if kn.is_empty() {
            return;
        }
        map.entry((sid.to_string(), kn))
            .and_modify(|cur| {
                if cur.as_deref() != Some(v) {
                    *cur = None;
                }
            })
            .or_insert_with(|| Some(v.to_string()));
    };
    for h in &candidates {
        let Some(ref c) = h.components else {
            continue;
        };
        record(&mut reg_to_ctry, &h.shard_id, c.region.as_deref(), c.country.as_deref());
        record(&mut cnty_to_ctry, &h.shard_id, c.county.as_deref(), c.country.as_deref());
        record(&mut loc_to_ctry, &h.shard_id, c.locality.as_deref(), c.country.as_deref());
        record(&mut cnty_to_reg, &h.shard_id, c.county.as_deref(), c.region.as_deref());
        record(&mut loc_to_reg, &h.shard_id, c.locality.as_deref(), c.region.as_deref());
    }

    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| {
                component_richness(b.components.as_ref())
                    .cmp(&component_richness(a.components.as_ref()))
            })
    });
    let mut results: Vec<TxgHit> = Vec::with_capacity(limit);
    for c in candidates {
        if let Some(existing) = results.iter_mut().find(|e| {
            let same_place = e.name.eq_ignore_ascii_case(&c.name)
                || (c.layer == "street"
                    && matches!(e.layer.as_str(), "address" | "parcel")
                    && e.components
                        .as_ref()
                        .and_then(|ec| ec.street.as_deref())
                        .is_some_and(|st| st.eq_ignore_ascii_case(&c.name)));
            same_place && haversine_meters(e.lat, e.lon, c.lat, c.lon) < 150.0
        }) {
            // Merge richer admin hierarchy from overlapping border shards (e.g. `us_ny` supplying
            // `region = New York` when `us_nj` tied on score, or `fr_idf` over `fr_north`).
            if e_can_merge_components(existing, &c) {
                if let (Some(ec), Some(cc)) = (existing.components.as_mut(), c.components.as_ref()) {
                    let changed = if (existing.score - c.score).abs() <= 0.05
                        && component_richness(Some(cc)) > component_richness(Some(ec))
                    {
                        *ec = cc.clone();
                        existing.shard_id = c.shard_id.clone();
                        true
                    } else {
                        ec.merge_missing_from(cc)
                    };
                    if changed {
                        if existing.postcode.is_none() && ec.postcode.is_some() {
                            existing.postcode = ec.postcode.clone();
                        }
                        existing.label = super::admin::format_address_label(&existing.name, ec);
                    }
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
    if let Some(top_score) = results.first().map(|h| h.score) {
        // Attenuate runner-up confidences smoothly by their score deficit relative to #1 so
        // weaker secondary alternatives (e.g. region-only matches trailing a city+region match)
        // never display saturated 0.97-0.98 confidence alongside a clearly superior #1 hit.
        for hit in results.iter_mut().skip(1) {
            let gap = (top_score - hit.score).max(0.0);
            if gap > 0.25 {
                let rel = (-(gap - 0.25) * 0.28).exp();
                hit.confidence = ((hit.confidence * rel) * 1000.0).round() / 1000.0;
            }
        }
    }
    let lookup = |map: &std::collections::HashMap<(String, String), Option<String>>,
                  sid: &str,
                  k: Option<&str>|
     -> Option<String> {
        let kn = normalize_attribute(k?);
        if kn.is_empty() {
            return None;
        }
        map.get(&(sid.to_string(), kn)).and_then(|v| v.clone())
    };
    for h in &mut results {
        if matches!(h.layer.as_str(), "country" | "direct") {
            continue;
        }
        let Some(ref mut c) = h.components else {
            continue;
        };
        let mut changed = false;
        if c.region.is_none() && h.layer != "region" {
            if let Some(reg) = lookup(&cnty_to_reg, &h.shard_id, c.county.as_deref())
                .or_else(|| lookup(&loc_to_reg, &h.shard_id, c.locality.as_deref()))
            {
                c.region = Some(reg);
                changed = true;
            }
        }
        if c.country.is_none() {
            if let Some(ctry) = lookup(&reg_to_ctry, &h.shard_id, c.region.as_deref())
                .or_else(|| lookup(&cnty_to_ctry, &h.shard_id, c.county.as_deref()))
                .or_else(|| lookup(&loc_to_ctry, &h.shard_id, c.locality.as_deref()))
            {
                c.country = Some(ctry);
                changed = true;
            }
        }
        if changed {
            c.sync_country_code();
            h.label = super::admin::format_address_label(&h.name, c);
        }
    }
    results
}

#[inline]
fn e_can_merge_components(existing: &TxgHit, cand: &TxgHit) -> bool {
    existing.name.eq_ignore_ascii_case(&cand.name)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_attenuates_distant_runner_up_confidence_and_dedups_same_street_fallback() {
        let top = TxgHit {
            name: "315 Rue Saint-Olivier".into(),
            label: "315 Rue Saint-Olivier, Québec".into(),
            lat: 46.80954,
            lon: -71.22449,
            layer: "address".into(),
            match_level: "interpolated".into(),
            score: 13.08,
            confidence: 0.984,
            components: Some(TxgComponents {
                street: Some("Rue Saint-Olivier".into()),
                locality: Some("Québec".into()),
                ..TxgComponents::default()
            }),
            ..TxgHit::default()
        };
        let same_street_dup = TxgHit {
            name: "Rue Saint-Olivier".into(),
            label: "Rue Saint-Olivier, Québec".into(),
            lat: 46.80960,
            lon: -71.22450,
            layer: "street".into(),
            match_level: "street".into(),
            score: 9.0,
            confidence: 0.72,
            ..TxgHit::default()
        };
        let runner_up = TxgHit {
            name: "315 Rue Saint Olivier".into(),
            label: "315 Rue Saint Olivier, Saint-Alexis-des-Monts, Québec".into(),
            lat: 46.46685,
            lon: -73.15081,
            layer: "address".into(),
            match_level: "interpolated".into(),
            score: 10.265,
            confidence: 0.977,
            ..TxgHit::default()
        };

        let out = dedup_ranked_hits(vec![runner_up, same_street_dup, top], 3);
        assert_eq!(out.len(), 2, "same-street fallback within 150m should dedup against address hit");
        assert_eq!(out[0].confidence, 0.984, "top-1 confidence must stay untouched");
        assert!(
            out[1].confidence < 0.55,
            "runner-up trailing by 2.8 pts should attenuate below 0.55, got {}",
            out[1].confidence
        );
    }
}

