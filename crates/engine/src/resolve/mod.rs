//! Candidate resolution, rooftop/parcel snapping, and ranking for SQLite shard queries.

mod geom;
mod label;
mod scoring;
mod select;

pub(crate) use geom::is_outside_matched_locality_polygon;
pub(crate) use label::{
    append_context_label, append_context_label_with_postcode, format_entity_label,
};
pub(crate) use scoring::{
    avg_text_score, build_rank_features, classify_match_level, compute_score,
    compute_token_diagnostics, house_kind_priority, is_container_layer,
    postcode_concordance_adjust, profile_score_adjustment,
};
pub(crate) use select::{
    attr_has_street_suffix, effective_housenumber_for_street, is_house_number_adjacent,
};

use geom::{
    find_best_street_intersection, is_outside_matched_admin_polygon, snap_street_to_micro_postcode,
};
use scoring::apply_intra_shard_grounding_guard;
use select::{
    extract_query_directional, is_lga_council_name, is_overture_city_state_placeholder_ent,
    parse_adjacent_house_range, select_primary_entity, select_top_entities_single_amr,
    strip_lga_wrapper,
};

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use geo::{BoundingRect, Geometry};
use serde::{Deserialize, Serialize};
use texspace_index::{EntityRecord, HouseMatchKind, HouseNumberResolution, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, geometry_to_compact_geojson, haversine_meters, Footprint};
use texspace_text::{
    count_meaningful_tokens, extract_unmapped_house_numbers, is_likely_zip_token,
    normalize_attribute, SubPremise,
};
pub(crate) use texspace_text::{
    canonical_dir_str, directional_concordance_adjust, extract_query_postcodes,
    extract_street_directional, is_directional, is_fine_unit_postcode, is_housenumber_modifier,
    is_single_unit_letter, is_unit_designator, try_hyphenated_zone_prefix,
};

use crate::ranker::score_and_calibrate;
use crate::rescue::try_focus_scoped_lazy_amr_rescue;
use crate::search::{Amr, Interpretation};
use crate::RankingProfile;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResult {
    pub entity_id: i64,
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub score: f64,
    pub confidence: f64,
    /// Legacy match type: `"parcel"`, `"parcel_apn"`, `"address"`, `"interpolated"`, `"intersection"`, or `"entity"`.
    pub match_type: String,
    /// Explicit structured granularity & fallback level:
    /// `"parcel_apn"`, `"parcel"`, `"rooftop"`, `"interpolated_building"`, `"interpolated"`,
    /// `"intersection"`, `"poi"`, `"street"`, `"neighbourhood"`, `"postalcode"`, `"locality"`,
    /// `"region"`, `"fallback_postalcode"`, `"fallback_locality"`, `"fallback_region"`, or `"autocomplete"`.
    pub match_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    /// Canonical extracted secondary unit / sub-premise (`"Apt 4B"`, `"Suite 300"`, `"Floor 3"`, `"PO Box 1234"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parcel_geometry: Option<serde_json::Value>,
    pub matched_attributes: Vec<String>,
    /// Query tokens explained by this interpretation.
    #[serde(default)]
    pub matched_tokens: Vec<String>,
    /// Meaningful query tokens not explained by this interpretation.
    #[serde(default)]
    pub unmatched_tokens: Vec<String>,
    /// Query tokens that matched another valid geographic place in the index which spatially
    /// conflicted with this interpretation (e.g. `"oakland"` in `"4865 Mission St 94112 Oakland"`).
    #[serde(default)]
    pub conflicting_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_features: Option<Vec<f32>>,
    /// Optional bounding box `[min_lat, min_lon, max_lat, max_lon]` for region/cell camera framing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    /// Optional closed GeoJSON polygon ring `[[lon, lat], ...]` for spatial cell/tile overlays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polygon: Option<Vec<[f64; 2]>>,
    /// Optional GeoJSON `Polygon` or `MultiPolygon` boundary for regions, cities, postcodes, parcels, or cells.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<serde_json::Value>,
    /// Optional suggested MapLibre zoom level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
}

fn entity_container_bounds(ent: &EntityRecord) -> (Option<[f64; 4]>, Option<serde_json::Value>) {
    if !matches!(
        ent.layer,
        Layer::Country
            | Layer::Region
            | Layer::County
            | Layer::Locality
            | Layer::Macrohood
            | Layer::Neighbourhood
            | Layer::PostalCode
    ) {
        return (None, None);
    }
    let Some(geom) = ent.geometry.as_ref() else {
        return (None, None);
    };
    let gj = geometry_to_compact_geojson(geom, 16);
    let bb = geom.bounding_rect().and_then(|r| {
        let (min_lat, min_lon, max_lat, max_lon) = (r.min().y, r.min().x, r.max().y, r.max().x);
        if !min_lat.is_finite()
            || !min_lon.is_finite()
            || !max_lat.is_finite()
            || !max_lon.is_finite()
        {
            return None;
        }
        let dlat = max_lat - min_lat;
        let dlon = max_lon - min_lon;
        if dlat < 0.0005 || dlon < 0.0005 || dlon >= 170.0 {
            return None;
        }
        Some([min_lat, min_lon, max_lat, max_lon])
    });
    (bb, gj)
}

/// Resolve the top TEXSPACE interpretations against the SQLite entity/address tables,
/// perform exact geometric cross-street intersection and house-number refinement, and rank.
#[allow(clippy::too_many_arguments)]
pub fn resolve_and_rank(
    reader: &IndexReader,
    tokens: &[String],
    amrs: &[Amr],
    interpretations: &[Interpretation],
    focus_point: Option<(f64, f64)>,
    profile: RankingProfile,
    include_features: bool,
    limit: usize,
) -> Result<Vec<SearchResult>> {
    resolve_and_rank_with_unit(
        reader,
        tokens,
        amrs,
        interpretations,
        focus_point,
        profile,
        include_features,
        limit,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_and_rank_with_unit(
    reader: &IndexReader,
    tokens: &[String],
    amrs: &[Amr],
    interpretations: &[Interpretation],
    focus_point: Option<(f64, f64)>,
    profile: RankingProfile,
    include_features: bool,
    limit: usize,
    sub_premise: Option<&SubPremise>,
) -> Result<Vec<SearchResult>> {
    if interpretations.is_empty() {
        return Ok(Vec::new());
    }

    let unit_mask = sub_premise.map(|u| u.token_mask).unwrap_or(0);
    let is_po_box = sub_premise.is_some_and(|u| u.is_po_box);
    let address_unit_display: Option<String> = sub_premise
        .filter(|u| !u.is_po_box)
        .map(|u| u.display.clone());
    let po_box_display: Option<String> = sub_premise
        .filter(|u| u.is_po_box)
        .map(|u| u.display.clone());

    // Count meaningful (non-stopword, non-unit-designator/unit-value) query tokens for coverage.
    let meaningful_token_count = count_meaningful_tokens(tokens, unit_mask).max(1) as f64;

    // Bitmask of all query tokens participating in at least one exact AMR (used to flag
    // spatially conflicting geographic tokens such as `"oakland"` in `"4865 Mission St 94112 Oakland"`).
    let mut exact_amr_token_mask: u64 = 0;
    for amr in amrs {
        if amr.exact {
            exact_amr_token_mask |= amr.subseq.mask;
        }
    }

    // Track any exact-matched OR likely 4–5 digit postal code OR fine unit postcode (UK/CA/NL
    // full postcodes like `CB24 5NQ`, `AB11 6DB`, `V6H 3J9`, `2012ST`) in the query so
    // interpretations that drop a valid postal code to chase a remote street address get penalized.
    let mut query_zip_mask: u64 = 0;
    let mut fine_unit_zip_mask: u64 = 0;
    let mut exact_zip_centers: Vec<(u64, f64, f64)> = Vec::new();
    for amr in amrs {
        if amr.exact {
            let is_num_zip = amr.subseq.len == 1
                && (4..=5).contains(&amr.attr.norm.len())
                && amr.attr.norm.chars().all(|c| c.is_ascii_digit());
            let is_fine_intl_zip = (1..=2).contains(&amr.subseq.len)
                && is_fine_unit_postcode(&amr.attr.norm);
            if is_num_zip || is_fine_intl_zip {
                query_zip_mask |= amr.subseq.mask;
                if is_fine_intl_zip {
                    fine_unit_zip_mask |= amr.subseq.mask;
                }
                if (is_fine_intl_zip || amr.attr.norm.len() == 5)
                    && amr.attr.footprint.area_steradians() < 5.0e-5
                {
                    if let Some((zla, zlo)) = amr.attr.footprint.approx_center() {
                        exact_zip_centers.push((amr.subseq.mask, zla, zlo));
                    }
                }
            }
        }
    }
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) == 0 && is_likely_zip_token(tokens, idx, tok) {
            query_zip_mask |= 1u64 << idx;
        }
    }
    // Extract compact normalized international postal codes from the query (US/DE/FR 5-digit,
    // AU/CH/BE/AT/DK/NO 4-digit, UK/CA/NL alphanumeric, PL `47-330` / BR `33933-644` split pairs)
    // so rooftop lookup and ranking strictly prefer postcode-concordant addresses!
    let query_postcodes = extract_query_postcodes(tokens, unit_mask);
    let has_intersection_connector = tokens
        .iter()
        .any(|t| matches!(t.as_str(), "and" | "at" | "corner"));

    // Resolve up to top 20 interpretations (paper Section 3: typically 10–20).
    let max_interp = interpretations.len().min(20);
    let mut raw_results: Vec<SearchResult> = Vec::new();
    let mut has_strong_exact_hit = false;

    for interp in &interpretations[..max_interp] {
        // Fetch matching entity IDs per AMR within `interp.focus`.
        let mut entities_per_amr: Vec<Vec<EntityRecord>> = Vec::with_capacity(interp.amr_indices.len());
        let mut all_entity_ids: HashSet<i64> = HashSet::new();
        let mut eids_per_amr: Vec<Vec<i64>> = Vec::with_capacity(interp.amr_indices.len());

        for &amr_idx in &interp.amr_indices {
            let amr = &amrs[amr_idx];
            let mut eids = Vec::new();
            // When a focus point (e.g. origin IP or explicit focus.point) is provided on a broad
            // interpretation focus (state/country scale), probe a ~60 km S2 disk around the focus
            // point first so local streets/POIs (like `"Main Street"` near SF inside all of CA)
            // are guaranteed to enter the candidate pool before filling from the broader shard.
            if let Some((fla, flo)) = focus_point {
                // Progressive tight-to-metro S2 disk probe so high-frequency chains/streets
                // (`"Starbucks"`, `"Clark Street"`, `"Main Street"`) always materialize the user's
                // immediate local matches before broader metro/state postings fill the cap — even
                // when dispersed street S2 cells sum to a small total area (`< 5e-5` sr).
                for (rad_m, cap) in [
                    (1_500.0, 24usize),
                    (6_000.0, 28usize),
                    (25_000.0, 32usize),
                    (60_000.0, 32usize),
                ] {
                    if eids.len() >= 12 {
                        break;
                    }
                    let local_cap = texspace_spatial::cover_point(fla, flo, rad_m, 10);
                    let local_focus = interp.focus.galloping_intersect(&local_cap);
                    if !local_focus.is_empty() {
                        let local_eids = reader.lookup_entities_for_attr_focus(
                            amr.attr.attr_id,
                            &local_focus,
                            cap,
                        )?;
                        for eid in local_eids {
                            if !eids.contains(&eid) {
                                eids.push(eid);
                                if eids.len() >= cap {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if eids.len() < 80 {
                let extra =
                    reader.lookup_entities_for_attr_focus(amr.attr.attr_id, &interp.focus, 80)?;
                for eid in extra {
                    if !eids.contains(&eid) {
                        eids.push(eid);
                        if eids.len() >= 80 {
                            break;
                        }
                    }
                }
            }
            for &eid in &eids {
                all_entity_ids.insert(eid);
            }
            eids_per_amr.push(eids);
        }

        if all_entity_ids.is_empty() {
            continue;
        }

        let eid_vec: Vec<i64> = all_entity_ids.into_iter().collect();
        let fetched = reader.fetch_entities_by_ids(&eid_vec)?;
        let ent_map: HashMap<i64, EntityRecord> =
            fetched.into_iter().map(|e| (e.entity_id, e)).collect();

        for eids in eids_per_amr {
            let recs: Vec<EntityRecord> = eids
                .into_iter()
                .filter_map(|id| ent_map.get(&id).cloned())
                .collect();
            entities_per_amr.push(recs);
        }

        // Identify unmapped candidate house-number tokens (skipping extracted sub-premise & PO Box tokens).
        let unmapped_house_nums =
            extract_unmapped_house_numbers(tokens, interp.covered_mask | unit_mask);

        // Collect all resolved entities across the AMRs of this interpretation.
        let all_ents: Vec<&EntityRecord> = entities_per_amr.iter().flatten().collect();
        if all_ents.is_empty() {
            continue;
        }

        let focus_center = interp.focus.approx_center();
        // When a narrow administrative container matched on a non-street-suffix AMR
        // (PostalCode > Neighbourhood > Macrohood > Locality), prefer its official urban-core
        // point as the spatial tiebreak anchor over the raw geometric midpoint of a sprawling
        // metro polygon (e.g. Sydney CBD vs Parramatta, Central London vs Essex). Ignoring
        // street-suffix AMRs prevents a hamlet literally named "Baker Street" from hijacking
        // the city anchor away from "London".
        let anchor_center = interp
            .amr_indices
            .iter()
            .zip(entities_per_amr.iter())
            .filter(|&(&amr_idx, _)| !attr_has_street_suffix(&amrs[amr_idx].attr.norm))
            .flat_map(|(&amr_idx, group)| {
                let area_sr = amrs[amr_idx].attr.footprint.area_steradians().max(1e-11);
                let group_has_locality = group
                    .iter()
                    .any(|e| matches!(e.layer, Layer::Locality | Layer::Macrohood));
                group.iter().filter_map(move |e| {
                    if matches!(
                        e.layer,
                        Layer::PostalCode | Layer::Macrohood | Layer::Locality
                    ) || (e.layer == Layer::Neighbourhood && !group_has_locality)
                    {
                        Some((e, area_sr))
                    } else {
                        None
                    }
                })
            })
            .max_by(|(a, area_a), (b, area_b)| {
                let rank = |e: &EntityRecord, area_sr: f64| -> u8 {
                    match e.layer {
                        // Compact towns / European communes (`popularity < 0.72 && area < 5e-6 sr`
                        // ≈ < 200 km²) are narrower than multi-commune rural PostalCodes
                        // (e.g. France `31140 Castelginest`, `59540 Caudry`, Poland `47-330 Zdzieszowice`),
                        // while inside major metros (`NYC`, `Austin`, `London`, `Melbourne`) the
                        // PostalCode remains much narrower than the whole city.
                        Layer::Locality if e.popularity < 0.72 && area_sr < 5.0e-6 => 5,
                        Layer::PostalCode => 4,
                        Layer::Neighbourhood => 3,
                        Layer::Macrohood => 2,
                        Layer::Locality => 1,
                        _ => 0,
                    }
                };
                rank(a, *area_a)
                    .cmp(&rank(b, *area_b))
                    .then_with(|| a.popularity.total_cmp(&b.popularity))
            })
            .map(|(e, _)| (e.lat, e.lon))
            .or(focus_center);
        let matched_attrs: Vec<String> = interp
            .amr_indices
            .iter()
            .map(|&i| amrs[i].attr.norm.clone())
            .collect();

        // Penalize interpretations with <= 1 non-region/country AMR (e.g. just `["paula st"]` or
        // `["12th st", "ca"]` or `["via 24 maggio", "emilia romagna"]`) that completely drop a
        // valid postal code present in the query (prevents remote street hits across counties or
        // across shards from beating the real ZIP/city). Treat a group containing a Country/Region
        // without any Locality/Macrohood/PostalCode/Neighbourhood/Street as broad-only even when
        // an incidental Overture venue shares the state/region name.
        let non_admin_broad_amrs = entities_per_amr
            .iter()
            .filter(|group| {
                if group.is_empty() {
                    return false;
                }
                let has_broad = group
                    .iter()
                    .any(|e| matches!(e.layer, Layer::Country | Layer::Region));
                let has_local_or_street = group.iter().any(|e| {
                    matches!(
                        e.layer,
                        Layer::Locality
                            | Layer::Macrohood
                            | Layer::PostalCode
                            | Layer::Neighbourhood
                            | Layer::Microhood
                            | Layer::Street
                            | Layer::Address
                            | Layer::Parcel
                    )
                });
                !(has_broad && !has_local_or_street)
            })
            .count();
        let interp_cov_ratio =
            (interp.covered_mask.count_ones() as f64) / meaningful_token_count;
        let dropped_zip_penalty = if query_zip_mask != 0
            && (interp.covered_mask & query_zip_mask) == 0
            && (non_admin_broad_amrs <= 1 || interp_cov_ratio < 0.60)
        {
            2.8
        } else {
            0.0
        };

        // Check for exact cross-street intersection ONLY when >= 2 distinct AMRs matched Street
        // entities AND there is no unmapped house number AND either an intersection connector
        // (`and`/`at`/`corner`) is present or both street AMRs carry street suffixes.
        let street_groups: Vec<(&Amr, Vec<&EntityRecord>)> = interp
            .amr_indices
            .iter()
            .zip(entities_per_amr.iter())
            .filter_map(|(&amr_idx, group)| {
                let streets: Vec<&EntityRecord> =
                    group.iter().filter(|e| e.layer == Layer::Street).collect();
                if streets.is_empty() {
                    None
                } else {
                    Some((&amrs[amr_idx], streets))
                }
            })
            .collect();

        let allow_intersection = unmapped_house_nums.is_empty()
            && street_groups.len() >= 2
            && (has_intersection_connector
                || (attr_has_street_suffix(&street_groups[0].0.attr.norm)
                    && attr_has_street_suffix(&street_groups[1].0.attr.norm)));

        let mut produced_intersection = false;
        if allow_intersection {
            if let Some((s1, s2, ix_lat, ix_lon, dist_m)) =
                find_best_street_intersection(&street_groups[0].1, &street_groups[1].1)
            {
                if dist_m <= 200.0 {
                    let covered_tokens = interp.covered_mask.count_ones() as f64;
                    let avg_text = avg_text_score(&interp.amr_indices, amrs);
                    let (matched_tokens, unmatched_tokens, conflicting_tokens) =
                        compute_token_diagnostics(tokens, interp.covered_mask, exact_amr_token_mask, unit_mask);
                    let ix_has_admin_amr = all_ents.iter().any(|e| is_container_layer(e.layer));
                    let unanchored_ix_penalty = if !unmatched_tokens.is_empty() && !ix_has_admin_amr {
                        3.2
                    } else {
                        0.0
                    };
                    let heuristic = compute_score(
                        (covered_tokens / meaningful_token_count).min(1.0),
                        avg_text,
                        0.95, // intersection specificity
                        0.5,
                        interp.focus.area_steradians(),
                        0.0,
                        1.4, // verified cross-street boost
                        focus_point,
                        (ix_lat, ix_lon),
                    ) - dropped_zip_penalty
                        - unanchored_ix_penalty;
                    let feats = build_rank_features(
                        covered_tokens,
                        meaningful_token_count,
                        &interp.amr_indices,
                        amrs,
                        None,
                        0.95,
                        0.5,
                        interp.focus.area_steradians(),
                        None,
                        false,
                        true,
                        false,
                        0.0,
                        dropped_zip_penalty > 0.0,
                        s1.source == Source::Overture,
                        focus_point,
                        (ix_lat, ix_lon),
                        false,
                    );
                    let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
                    score += profile_score_adjustment(
                        profile,
                        Layer::Street,
                        None,
                        false,
                        true,
                        false,
                        0.5,
                        0.0,
                        (covered_tokens / meaningful_token_count).min(1.0),
                        false,
                    );
                    let label = format!("{} & {}", s1.name, s2.name);
                    raw_results.push(SearchResult {
                        entity_id: s1.entity_id,
                        source: s1.source,
                        layer: Layer::Street,
                        source_id: format!("{}&{}", s1.source_id, s2.source_id),
                        name: label.clone(),
                        label: append_context_label(reader, &label, &all_ents)?,
                        lat: ix_lat,
                        lon: ix_lon,
                        score,
                        confidence,
                        match_type: "intersection".to_string(),
                        match_level: "intersection".to_string(),
                        housenumber: None,
                        unit: None,
                        apn: None,
                        parcel_geometry: None,
                        matched_attributes: matched_attrs.clone(),
                        matched_tokens,
                        unmatched_tokens,
                        conflicting_tokens,
                        rank_features: include_features.then(|| feats.to_array().to_vec()),
                        bbox: None,
                        polygon: None,
                        geometry: None,
                        zoom: None,
                    });
                    if (covered_tokens / meaningful_token_count) >= 0.80 && dropped_zip_penalty == 0.0
                    {
                        has_strong_exact_hit = true;
                    }
                    produced_intersection = true;
                }
            }
        }

        // Try post-TEXSPACE 3-tier house-number resolution ONLY when the house number token is
        // token-adjacent to the matched street AMR (prevents attaching house number `421` before
        // a fake street to `"Old San Francisco Road"` 3 tokens away!).
        // Pool sibling segments of the same normalized street name (preserving directional identity
        // so `"e washington blvd"` and `"w washington blvd"` stay distinct) across Level-10 S2 cell
        // borders, and score directional concordance explicitly.
        // Tuple: (rep_ent, hit, tok_idx, dir_adj, pos_bias, extra_covered, extra_cov_mask)
        let mut best_addr_hit: Option<(
            &EntityRecord,
            HouseNumberResolution,
            usize,
            f64,
            f64,
            usize,
            u64,
        )> = None;
        if !unmapped_house_nums.is_empty() {
            for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                let amr_sub = &amrs[amr_idx].subseq;
                let (q_dir, dir_outside_sub) = extract_query_directional(tokens, amr_sub);
                let has_leading_hn = unmapped_house_nums.iter().any(|(idx, lh)| {
                    *idx < amr_sub.start
                        && is_house_number_adjacent(tokens, *idx, amr_sub)
                        && lh.len() <= 5
                        && (*idx >= 64 || (query_zip_mask & (1u64 << *idx)) == 0)
                });

                // Group sibling street segments by normalized name (retains E/W/N/S distinction).
                let mut street_buckets: HashMap<String, Vec<&EntityRecord>> = HashMap::new();
                for ent in group {
                    if ent.layer == Layer::Street {
                        street_buckets
                            .entry(normalize_attribute(&ent.name))
                            .or_default()
                            .push(ent);
                    }
                }
                if street_buckets.is_empty() {
                    continue;
                }

                for (street_norm, mut segs) in street_buckets {
                    if let Some((fla, flo)) = anchor_center {
                        segs.sort_unstable_by(|a, b| {
                            haversine_meters(a.lat, a.lon, fla, flo)
                                .total_cmp(&haversine_meters(b.lat, b.lon, fla, flo))
                        });
                    }
                    // Bound per-street segment probing so high-frequency names (e.g. 200+ rural
                    // French "Rue Émile Zola" segments) keep worst-case resolve latency bounded.
                    if segs.len() > 24 {
                        segs.truncate(24);
                    }
                    let seg_ids: Vec<i64> = segs.iter().map(|e| e.entity_id).collect();
                    let seg_geoms: Vec<&Geometry<f64>> = segs
                        .iter()
                        .filter_map(|e| e.geometry.as_ref())
                        .collect();
                    let street_dir = extract_street_directional(&street_norm);
                    let dir_adj = directional_concordance_adjust(q_dir, street_dir);

                    for (tok_idx, hn) in &unmapped_house_nums {
                        if !is_house_number_adjacent(tokens, *tok_idx, amr_sub) {
                            continue;
                        }
                        // Merge split unit letters (e.g. `"12 B Oak Dr"` -> `"12b"`) and hyphenated
                        // zone-number house prefixes (e.g. Hawaii `"98-1234 Main St"` -> `"981234"`).
                        let (effective_hn, unit_tok_covered) =
                            effective_housenumber_for_street(tokens, *tok_idx, hn, amr_sub);
                        let dir_tok_covered = usize::from(
                            dir_outside_sub && q_dir.is_some() && q_dir == street_dir,
                        );
                        let mut extra_covered = unit_tok_covered + dir_tok_covered;
                        let mut extra_mask = if *tok_idx < 64 { 1u64 << *tok_idx } else { 0 };
                        if unit_tok_covered > 0 && (*tok_idx + 1) < 64 {
                            extra_mask |= 1u64 << (*tok_idx + 1);
                        }
                        if dir_tok_covered > 0 {
                            if amr_sub.start > 0 && (amr_sub.start - 1) < 64 {
                                extra_mask |= 1u64 << (amr_sub.start - 1);
                            }
                            let end = amr_sub.start + amr_sub.len;
                            if end < tokens.len() && end < 64 && canonical_dir_str(&tokens[end]) == street_dir {
                                extra_mask |= 1u64 << end;
                            }
                        }

                        // Try leading house-number range / hyphenated block-lot number
                        // (`"12–16 Via Neri di Bicci"` -> `"12-16"` / `"12"` / `"16"`,
                        //  Queens `"18-31 Mott Ave"` / `"31-13 Ditmars"` -> `"1831"` / `"3113"`,
                        //  Hawaii `"98-1234"` -> `"981234"`), ranking exact candidates by
                        // postcode concordance and block-lot vs same-parity range geometry.
                        let mut resolved_hit: Option<HouseNumberResolution> = None;
                        let mut lookup_hn_for_sibling = effective_hn.clone();
                        if let Some((range_hn, end_hn, end_idx)) =
                            parse_adjacent_house_range(tokens, *tok_idx, amr_sub)
                        {
                            let a_str = tokens[*tok_idx].as_str();
                            let b_str = tokens[end_idx].as_str();
                            let n1: u32 = a_str.parse().unwrap_or(0);
                            let n2: u32 = b_str.parse().unwrap_or(0);
                            // A 1-digit + 2-digit ascending same-parity pair (`2-40`, `4-26`, `1-19`)
                            // is a street building range, never a concatenated block-lot house number.
                            let is_short_same_parity_range = a_str.len() == 1
                                && b_str.len() <= 2
                                && n2 > n1
                                && (n1 % 2 == n2 % 2);
                            let joined_opt = if !is_short_same_parity_range
                                && a_str.len() <= 3
                                && (2..=4).contains(&b_str.len())
                            {
                                Some(format!("{a_str}{b_str}"))
                            } else {
                                None
                            };
                            let prefers_block_lot = (a_str.len() >= 2 || b_str.len() >= 3)
                                && (b_str.starts_with('0')
                                    || n2 <= n1
                                    || (n1 % 2 != n2 % 2));

                            // 1. Exact hyphenated range string (`"7-9"`, `"288-290"`, `"12-16"`) wins first
                            //    when it matches without violating the query postcode.
                            if let Ok(Some(hit)) = reader.resolve_house_number_pooled_with_postcodes(
                                &seg_ids,
                                &range_hn,
                                &seg_geoms,
                                anchor_center,
                                &query_postcodes,
                            ) {
                                let pc_adj =
                                    postcode_concordance_adjust(&hit.postcode, &query_postcodes);
                                if matches!(
                                    hit.kind,
                                    HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact
                                ) && pc_adj >= 0.0
                                {
                                    resolved_hit = Some(hit);
                                }
                            }
                            // 2. Otherwise compare joined block-lot (`"1831"`) against range endpoints
                            //    (`"18"`, `"31"`) by match tier, postcode concordance, and block-lot geometry.
                            if resolved_hit.is_none() {
                                let mut best_cand: Option<(HouseNumberResolution, f64, String)> =
                                    None;
                                let mut cands: Vec<(&str, f64)> = Vec::with_capacity(3);
                                if let Some(ref j) = joined_opt {
                                    cands.push((
                                        j.as_str(),
                                        if prefers_block_lot { 0.35 } else { -0.20 },
                                    ));
                                }
                                cands.push((
                                    effective_hn.as_str(),
                                    if prefers_block_lot { -0.10 } else { 0.35 },
                                ));
                                cands.push((
                                    end_hn.as_str(),
                                    if prefers_block_lot { -0.20 } else { 0.25 },
                                ));
                                let mut start_endpoint: Option<HouseNumberResolution> = None;
                                let mut end_endpoint: Option<HouseNumberResolution> = None;
                                for (cand_hn, tie_bias) in cands {
                                    if let Ok(Some(hit)) = reader
                                        .resolve_house_number_pooled_with_postcodes(
                                            &seg_ids,
                                            cand_hn,
                                            &seg_geoms,
                                            anchor_center,
                                            &query_postcodes,
                                        )
                                    {
                                        if cand_hn == effective_hn.as_str() {
                                            start_endpoint = Some(hit.clone());
                                        } else if cand_hn == end_hn.as_str() {
                                            end_endpoint = Some(hit.clone());
                                        }
                                        let pc_adj = postcode_concordance_adjust(
                                            &hit.postcode,
                                            &query_postcodes,
                                        );
                                        let q = (house_kind_priority(hit.kind) as f64) * 2.5
                                            + pc_adj
                                            + tie_bias;
                                        if best_cand
                                            .as_ref()
                                            .is_none_or(|(_, prev_q, _)| q > *prev_q + 0.01)
                                        {
                                            best_cand = Some((hit, q, cand_hn.to_string()));
                                        }
                                    }
                                }
                                // For wide same-parity street building ranges (e.g. `156-292 Grattan St`),
                                // when both endpoints resolve on the same street span (<1.5 km apart),
                                // return the span midpoint instead of a single corner endpoint.
                                let is_wide_same_parity = !prefers_block_lot
                                    && n2 > n1
                                    && (n1 % 2 == n2 % 2)
                                    && (n2 - n1) >= 10;
                                if let Some((mut hit, _, used_hn)) = best_cand {
                                    if is_wide_same_parity {
                                        if let (Some(a), Some(b)) = (&start_endpoint, &end_endpoint) {
                                            let span_m = haversine_meters(a.lat, a.lon, b.lat, b.lon);
                                            if span_m > 20.0 && span_m < 1_500.0 {
                                                hit.lat = 0.5 * (a.lat + b.lat);
                                                hit.lon = 0.5 * (a.lon + b.lon);
                                                hit.housenumber = range_hn.clone();
                                            }
                                        }
                                    }
                                    lookup_hn_for_sibling = used_hn;
                                    resolved_hit = Some(hit);
                                }
                            }
                            if resolved_hit.is_some()
                                && (end_idx < 64)
                                && (extra_mask & (1u64 << end_idx)) == 0
                            {
                                extra_covered += 1;
                                extra_mask |= 1u64 << end_idx;
                            }
                        }
                        if resolved_hit.is_none() {
                            if let Some((joined_hn, prefix_idx)) = try_hyphenated_zone_prefix(
                                tokens,
                                *tok_idx,
                                &effective_hn,
                                interp.covered_mask,
                            ) {
                                lookup_hn_for_sibling = joined_hn.clone();
                                if let Ok(Some(hit)) = reader
                                    .resolve_house_number_pooled_with_postcodes(
                                        &seg_ids,
                                        &joined_hn,
                                        &seg_geoms,
                                        anchor_center,
                                        &query_postcodes,
                                    )
                                {
                                    if matches!(
                                        hit.kind,
                                        HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact
                                    ) {
                                        extra_covered += 1;
                                        if prefix_idx < 64 {
                                            extra_mask |= 1u64 << prefix_idx;
                                        }
                                        resolved_hit = Some(hit);
                                    }
                                }
                            }
                        }
                        // European house-number modifier (`20 bis` -> `"20bis"`, `"20b"`, `"20"`).
                        if resolved_hit.is_none()
                            && *tok_idx + 2 == amr_sub.start
                            && tokens
                                .get(*tok_idx + 1)
                                .is_some_and(|m| is_housenumber_modifier(m.as_str()))
                        {
                            let mod_tok = tokens[*tok_idx + 1].as_str();
                            let mod_short = format!("{hn}{}", &mod_tok[..1]);
                            for cand_hn in [effective_hn.as_str(), mod_short.as_str(), hn.as_str()] {
                                if let Ok(Some(hit)) = reader
                                    .resolve_house_number_pooled_with_postcodes(
                                        &seg_ids,
                                        cand_hn,
                                        &seg_geoms,
                                        anchor_center,
                                        &query_postcodes,
                                    )
                                {
                                    if matches!(
                                        hit.kind,
                                        HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact
                                    ) {
                                        lookup_hn_for_sibling = cand_hn.to_string();
                                        resolved_hit = Some(hit);
                                        break;
                                    } else if resolved_hit.is_none() {
                                        resolved_hit = Some(hit);
                                    }
                                }
                            }
                        }
                        if resolved_hit.is_none() {
                            if let Ok(Some(hit)) = reader.resolve_house_number_pooled_with_postcodes(
                                &seg_ids,
                                &effective_hn,
                                &seg_geoms,
                                anchor_center,
                                &query_postcodes,
                            ) {
                                resolved_hit = Some(hit);
                            }
                        }

                        // Sibling-segment spatial expansion: when focus-clipped segments missed an
                        // exact rooftop OR only found a conflicting-postcode address (common in
                        // rural/suburban areas where a single GeoNames postcode point centroid sits
                        // 3–12 km from outer segments of a long road like `"East 6th St 74074"` or
                        // `"Breite Straße 3, 16559"`), expand to nearby sibling segments of the
                        // SAME street attribute within ~18 km of `anchor_center`!
                        let needs_sibling_expansion = interp.amr_indices.len() >= 2
                            && anchor_center.is_some()
                            && match &resolved_hit {
                                None => true,
                                Some(h) => {
                                    h.kind == HouseMatchKind::StreetInterpolated
                                        || postcode_concordance_adjust(&h.postcode, &query_postcodes)
                                            < 0.0
                                        || is_outside_matched_locality_polygon(
                                            &all_ents, h.lat, h.lon,
                                        )
                                }
                            };
                        if needs_sibling_expansion {
                            if let Some((fla, flo)) = anchor_center {
                                if let Ok(near_segs) = reader.lookup_street_entities_for_attr_near(
                                    amrs[amr_idx].attr.attr_id,
                                    fla,
                                    flo,
                                    0.18,
                                    64,
                                ) {
                                    let mut same_name: Vec<EntityRecord> = near_segs
                                        .into_iter()
                                        .filter(|e| normalize_attribute(&e.name) == street_norm)
                                        .collect();
                                    same_name.sort_unstable_by(|a, b| {
                                        haversine_meters(a.lat, a.lon, fla, flo)
                                            .total_cmp(&haversine_meters(b.lat, b.lon, fla, flo))
                                    });
                                    if !same_name.is_empty() {
                                        let exp_ids: Vec<i64> =
                                            same_name.iter().map(|e| e.entity_id).collect();
                                        let exp_geoms: Vec<&Geometry<f64>> = same_name
                                            .iter()
                                            .filter_map(|e| e.geometry.as_ref())
                                            .collect();
                                        let sibling_cands: Vec<&str> =
                                            if lookup_hn_for_sibling != effective_hn {
                                                vec![
                                                    lookup_hn_for_sibling.as_str(),
                                                    effective_hn.as_str(),
                                                ]
                                            } else {
                                                vec![effective_hn.as_str()]
                                            };
                                        for cand_hn in sibling_cands {
                                            if let Ok(Some(exp_hit)) = reader
                                                .resolve_house_number_pooled_with_postcodes(
                                                    &exp_ids,
                                                    cand_hn,
                                                    &exp_geoms,
                                                    anchor_center,
                                                    &query_postcodes,
                                                )
                                            {
                                                let exp_pc_adj = postcode_concordance_adjust(
                                                    &exp_hit.postcode,
                                                    &query_postcodes,
                                                );
                                                let exp_dist = haversine_meters(
                                                    exp_hit.lat,
                                                    exp_hit.lon,
                                                    fla,
                                                    flo,
                                                );
                                                // Accept expanded hit ONLY if it never violates the
                                                // query postcode and either matches postcode explicitly
                                                // or sits within 12 km of anchor_center!
                                                let exp_valid = exp_pc_adj >= 0.0
                                                    && (exp_pc_adj > 0.0 || exp_dist <= 12_000.0);
                                                if exp_valid {
                                                    let take_exp = match &resolved_hit {
                                                        None => true,
                                                        Some(cur) => {
                                                            let cur_out = if is_outside_matched_locality_polygon(&all_ents, cur.lat, cur.lon) {
                                                                -2.0
                                                            } else {
                                                                0.0
                                                            };
                                                            let exp_out = if is_outside_matched_locality_polygon(&all_ents, exp_hit.lat, exp_hit.lon) {
                                                                -2.0
                                                            } else {
                                                                0.0
                                                            };
                                                            let cur_q = (house_kind_priority(
                                                                cur.kind,
                                                            )
                                                                as f64)
                                                                * 2.5
                                                                + postcode_concordance_adjust(
                                                                    &cur.postcode,
                                                                    &query_postcodes,
                                                                )
                                                                + cur_out;
                                                            let exp_q =
                                                                (house_kind_priority(exp_hit.kind)
                                                                    as f64)
                                                                    * 2.5
                                                                    + exp_pc_adj
                                                                    + exp_out;
                                                            exp_q > cur_q + 0.05
                                                        }
                                                    };
                                                    if take_exp {
                                                        if cand_hn != effective_hn {
                                                            if let Some((_, pidx)) =
                                                                try_hyphenated_zone_prefix(
                                                                    tokens,
                                                                    *tok_idx,
                                                                    &effective_hn,
                                                                    interp.covered_mask,
                                                                )
                                                            {
                                                                if pidx < 64
                                                                    && (extra_mask & (1u64 << pidx))
                                                                        == 0
                                                                {
                                                                    extra_covered += 1;
                                                                    extra_mask |= 1u64 << pidx;
                                                                }
                                                            }
                                                        }
                                                        resolved_hit = Some(exp_hit);
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Suffix-swap exact-rooftop upgrade: when a street only yielded an
                        // interpolation or missed its house number (e.g. user wrote `"537 S York Rd"`
                        // while OSM/OA stores `"South York Street"` with exact rooftop `537` in `60126`),
                        // probe local streets sharing the same base stem within ~6 km for an exact hit!
                        let needs_suffix_swap = anchor_center.is_some()
                            && match &resolved_hit {
                                None => true,
                                Some(h) => h.kind == HouseMatchKind::StreetInterpolated,
                            };
                        if needs_suffix_swap {
                            if let (Some((fla, flo)), Some(base_stem)) =
                                (anchor_center, texspace_text::strip_street_suffix(&street_norm))
                            {
                                if base_stem.len() >= 4 {
                                    let dlat = 0.055;
                                    let dlon = dlat / fla.to_radians().cos().abs().max(0.2);
                                    if let Ok(local_sts) = reader.fetch_streets_in_bbox(
                                        fla - dlat,
                                        flo - dlon,
                                        fla + dlat,
                                        flo + dlon,
                                        2_500,
                                    ) {
                                        let alt_ids: Vec<i64> = local_sts
                                            .into_iter()
                                            .filter(|(_, nm, _, _, _)| {
                                                let nn = normalize_attribute(nm);
                                                nn != street_norm
                                                    && texspace_text::strip_street_suffix(&nn)
                                                        .as_deref()
                                                        == Some(base_stem.as_str())
                                            })
                                            .map(|(id, _, _, _, _)| id)
                                            .collect();
                                        if !alt_ids.is_empty() {
                                            if let Ok(Some(alt_hit)) = reader
                                                .resolve_house_number_pooled_with_postcodes(
                                                    &alt_ids,
                                                    &effective_hn,
                                                    &[],
                                                    anchor_center,
                                                    &query_postcodes,
                                                )
                                            {
                                                let is_exact = matches!(
                                                    alt_hit.kind,
                                                    HouseMatchKind::ParcelExact
                                                        | HouseMatchKind::AddressExact
                                                );
                                                let pc_ok = postcode_concordance_adjust(
                                                    &alt_hit.postcode,
                                                    &query_postcodes,
                                                ) >= 0.0;
                                                let dist_ok = haversine_meters(
                                                    alt_hit.lat,
                                                    alt_hit.lon,
                                                    fla,
                                                    flo,
                                                ) <= 8_000.0;
                                                if is_exact && pc_ok && dist_ok {
                                                    resolved_hit = Some(alt_hit);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Locality-polygon containment guard: if the resolved house number landed
                        // outside a matched compact locality polygon (> 1.2 km from anchor, e.g.
                        // an adjacent commune sharing a multi-town postcode on a merged street),
                        // re-interpolate strictly among anchors inside the matched locality polygon.
                        if let Some(ref hit) = resolved_hit {
                            let far_from_anchor = anchor_center.is_some_and(|(fla, flo)| {
                                haversine_meters(hit.lat, hit.lon, fla, flo) > 1_200.0
                            });
                            if far_from_anchor
                                && is_outside_matched_locality_polygon(&all_ents, hit.lat, hit.lon)
                            {
                                if let Ok(Some(in_loc_hit)) = reader
                                    .resolve_house_number_with_spatial_filter(
                                        &seg_ids,
                                        &lookup_hn_for_sibling,
                                        &seg_geoms,
                                        anchor_center,
                                        &query_postcodes,
                                        |la, lo| !is_outside_matched_locality_polygon(&all_ents, la, lo),
                                    )
                                {
                                    resolved_hit = Some(in_loc_hit);
                                }
                            }
                        }

                        // Geometric coincident alias-street fallback: when a street polyline had
                        // no attached rooftop/parcel match (e.g. OSM `6th Avenue` vs OpenAddresses
                        // `Avenue of the Americas`, or `FM 685` vs `Farm to Market 685`), resolve
                        // through collinear street entities whose addresses run along this polyline.
                        if resolved_hit.is_none() && !seg_geoms.is_empty() {
                            if let Ok(Some(alias_hit)) = reader
                                .resolve_house_number_via_coincident_alias_streets(
                                    &seg_ids,
                                    &lookup_hn_for_sibling,
                                    &seg_geoms,
                                    anchor_center,
                                    &query_postcodes,
                                )
                            {
                                let alias_pc_adj = postcode_concordance_adjust(
                                    &alias_hit.postcode,
                                    &query_postcodes,
                                );
                                if alias_pc_adj >= 0.0 {
                                    resolved_hit = Some(alias_hit);
                                }
                            }
                        }

                        if let Some(hit) = resolved_hit {
                            let pc_adj = postcode_concordance_adjust(&hit.postcode, &query_postcodes);
                            // Validate spatial consistency against the actual S2 focus footprint,
                            // allowing postcode-verified hits (e.g. rural/suburban addresses inside
                            // a wide postcode whose GeoNames centroid is several km away) within 18 km!
                            let within_focus = interp.amr_indices.len() < 2
                                || !interp
                                    .focus
                                    .intersect(&cover_point(hit.lat, hit.lon, 2_000.0, 4))
                                    .is_empty()
                                || (pc_adj > 0.0
                                    && anchor_center.is_some_and(|(fla, flo)| {
                                        haversine_meters(hit.lat, hit.lon, fla, flo) <= 18_000.0
                                    }));
                            if !within_focus {
                                continue;
                            }
                            let rep_ent = segs
                                .iter()
                                .copied()
                                .find(|e| e.entity_id == hit.street_entity_id)
                                .unwrap_or(segs[0]);
                            let dist_to_focus = anchor_center
                                .map(|(fla, flo)| haversine_meters(hit.lat, hit.lon, fla, flo))
                                .unwrap_or(0.0);
                            // When a street has BOTH a leading house number (`6800 Cypress Rd`) AND
                            // a trailing bare number (`209` in `"6800 Cypress Rd 209 Plantation"`),
                            // prefer the leading house number over the undesignated trailing suite.
                            let is_trailing_after_leading = has_leading_hn
                                && *tok_idx >= amr_sub.start + amr_sub.len
                                && !tokens
                                    .get(amr_sub.start + amr_sub.len)
                                    .is_some_and(|t| matches!(t.as_str(), "no" | "nr" | "d"));
                            let pos_bias = if is_trailing_after_leading { -3.0 } else { 0.0 };
                            let new_quality = (house_kind_priority(hit.kind) as f64) * 2.5
                                + dir_adj
                                + pc_adj
                                + pos_bias;
                            let better = match &best_addr_hit {
                                None => true,
                                Some((_, prev, _, prev_dir_adj, prev_pos_bias, _, _)) => {
                                    let prev_pc_adj =
                                        postcode_concordance_adjust(&prev.postcode, &query_postcodes);
                                    let prev_quality =
                                        (house_kind_priority(prev.kind) as f64) * 2.5
                                            + prev_dir_adj
                                            + prev_pc_adj
                                            + prev_pos_bias;
                                    new_quality > prev_quality + 0.05
                                        || ((new_quality - prev_quality).abs() <= 0.05
                                            && dist_to_focus
                                                < anchor_center
                                                    .map(|(fla, flo)| {
                                                        haversine_meters(
                                                            prev.lat, prev.lon, fla, flo,
                                                        )
                                                    })
                                                    .unwrap_or(f64::INFINITY))
                                }
                            };
                            if better {
                                best_addr_hit = Some((
                                    rep_ent,
                                    hit,
                                    *tok_idx,
                                    dir_adj,
                                    pos_bias,
                                    extra_covered,
                                    extra_mask,
                                ));
                            }
                        }
                    }
                }
            }
        }

        if let Some((street_ent, hit, _tok_idx, dir_adj, _pos_bias, extra_covered, extra_mask)) =
            best_addr_hit
        {
            let covered_tokens =
                (interp.covered_mask.count_ones() as usize + 1 + extra_covered) as f64;
            let avg_text = avg_text_score(&interp.amr_indices, amrs);
            let (addr_boost, layer, source, source_id) = match hit.kind {
                HouseMatchKind::ParcelExact => (
                    2.2,
                    Layer::Parcel,
                    Source::Parcels,
                    format!(
                        "parcel:{}:{}",
                        hit.parcel_id.unwrap_or(0),
                        hit.apn.as_deref().unwrap_or("")
                    ),
                ),
                HouseMatchKind::AddressExact => (
                    1.8,
                    Layer::Address,
                    Source::OpenAddresses,
                    format!("addr:{}:{}", street_ent.entity_id, hit.housenumber),
                ),
                HouseMatchKind::StreetInterpolated => (
                    1.1,
                    Layer::Address,
                    Source::Osm,
                    format!("interp:{}:{}", street_ent.entity_id, hit.housenumber),
                ),
            };
            let cov_ratio = (covered_tokens / meaningful_token_count).min(1.0);
            // When an enclosing Locality matched alongside the street WITHOUT a narrower
            // PostalCode/Neighbourhood, gently favor rooftops near the locality's urban core
            // (e.g. `200 George Street, Sydney` CBD vs Parramatta 18 km away inside Greater Sydney).
            let has_postal_or_suburb = all_ents.iter().any(|e| {
                matches!(
                    e.layer,
                    Layer::PostalCode | Layer::Neighbourhood | Layer::Microhood
                )
            });
            let urban_core_bias = if !has_postal_or_suburb {
                all_ents
                    .iter()
                    .filter(|e| e.layer == Layer::Locality)
                    .map(|loc| {
                        let d_km = haversine_meters(hit.lat, hit.lon, loc.lat, loc.lon) / 1000.0;
                        0.16 / (1.0 + d_km / 6.0)
                    })
                    .fold(0.0f64, f64::max)
            } else {
                0.0
            };
            let pc_concordance = postcode_concordance_adjust(&hit.postcode, &query_postcodes);
            // If an ungrounded single-street interpretation (no agreeing city/postcode/suburb AMR)
            // explicitly conflicts with the query's postal code, penalize decisively so a remote
            // wrong-city address (e.g. Molinella `40062` vs Fidenza `43036`) never beats the real
            // city/postcode — while preserving genuine in-city ZIP-boundary rooftops (e.g. Memphis
            // `38117` vs `38137` where `non_admin_broad_amrs >= 2` because the city matched!).
            let ungrounded_pc_conflict = if pc_concordance < 0.0 && non_admin_broad_amrs <= 1 {
                3.0
            } else {
                0.0
            };
            // When the query matched a compact Locality polygon (e.g. a European commune or small
            // town sharing a multi-commune rural postal code like FR `60700 Pont-Sainte-Maxence` vs
            // neighboring `Sacy-le-Grand`), penalize hits that spilled > ~650 m outside the town's
            // polygon so real in-town streets/rooftops win while unincorporated rural addresses
            // (where no in-town street matches) still rank #1 above coarse fallbacks.
            let outside_compact_locality =
                is_outside_matched_locality_polygon(&all_ents, hit.lat, hit.lon);
            let out_of_locality_penalty = if outside_compact_locality { 2.0 } else { 0.0 };
            let heuristic = compute_score(
                cov_ratio,
                avg_text,
                layer.specificity_weight(),
                street_ent.popularity.max(0.5),
                interp.focus.area_steradians(),
                addr_boost,
                0.0,
                focus_point,
                (hit.lat, hit.lon),
            ) + dir_adj
                + urban_core_bias
                + pc_concordance
                - dropped_zip_penalty
                - ungrounded_pc_conflict
                - out_of_locality_penalty;
            let feats = build_rank_features(
                covered_tokens,
                meaningful_token_count,
                &interp.amr_indices,
                amrs,
                None,
                layer.specificity_weight(),
                street_ent.popularity.max(0.5),
                interp.focus.area_steradians(),
                Some(hit.kind),
                hit.building_snapped,
                false,
                false,
                dir_adj,
                dropped_zip_penalty > 0.0,
                source == Source::Overture,
                focus_point,
                (hit.lat, hit.lon),
                false,
            );
            let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
            score += profile_score_adjustment(
                profile,
                layer,
                Some(hit.kind),
                hit.building_snapped,
                false,
                hit.apn.is_some(),
                street_ent.popularity.max(0.5),
                dir_adj,
                cov_ratio,
                false,
            );
            let (matched_tokens, unmatched_tokens, conflicting_tokens) = compute_token_diagnostics(
                tokens,
                interp.covered_mask | extra_mask,
                exact_amr_token_mask,
                unit_mask,
            );
            let has_admin_amr = all_ents.iter().any(|e| is_container_layer(e.layer));
            let ungrounded_fictional_interp = hit.kind == HouseMatchKind::StreetInterpolated
                && unmatched_tokens.len() >= 2
                && !has_admin_amr;
            let (layer, match_type_str, match_level, confidence) = if ungrounded_fictional_interp {
                (
                    Layer::Street,
                    "entity",
                    "street".to_string(),
                    confidence.min(0.45),
                )
            } else {
                let ml = classify_match_level(
                    layer,
                    Some(hit.kind),
                    hit.building_snapped,
                    false,
                    !unmatched_tokens.is_empty(),
                );
                (layer, hit.kind.as_str(), ml, confidence)
            };
            let name = format!("{} {}", hit.housenumber, street_ent.name);
            let label = append_context_label_with_postcode(
                reader,
                &name,
                &all_ents,
                (!hit.postcode.is_empty()).then_some(hit.postcode.as_str()),
            )?;
            let parcel_geometry = hit
                .parcel_geom
                .as_ref()
                .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
            if matches!(
                hit.kind,
                HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact
            ) && (covered_tokens / meaningful_token_count) >= 0.80
                && dir_adj >= 0.0
                && dropped_zip_penalty == 0.0
                && ungrounded_pc_conflict == 0.0
                && !outside_compact_locality
            {
                has_strong_exact_hit = true;
            }
            raw_results.push(SearchResult {
                entity_id: street_ent.entity_id,
                source,
                layer,
                source_id,
                name,
                label,
                lat: hit.lat,
                lon: hit.lon,
                score,
                confidence,
                match_type: match_type_str.to_string(),
                match_level,
                housenumber: Some(hit.housenumber),
                unit: address_unit_display.clone(),
                apn: hit.apn,
                parcel_geometry,
                matched_attributes: matched_attrs.clone(),
                matched_tokens,
                unmatched_tokens,
                conflicting_tokens,
                rank_features: include_features.then(|| feats.to_array().to_vec()),
                bbox: None,
                polygon: None,
                geometry: None,
                zoom: None,
            });
            // If the hit spilled outside a matched compact Locality polygon (e.g. a neighboring
            // village sharing a rural postal code), still run focus-scoped street rescue centered
            // on the queried town (`anchor_center`) so an exact in-town variant (`Rue Gambetta` ->
            // `Rue Léon Gambetta`) can outrank the out-of-town hit.
            if !outside_compact_locality {
                continue;
            }
        }

        if produced_intersection {
            continue;
        }

        // Paper-aligned Focus-Scoped Lazy AMR Expansion (Sengar et al. ACMGIS '07, Sec. 5.5):
        // Strictly lazy — skipped once a strong exact parcel/address/intersection hit is already
        // resolved, and evaluated inside compact focuses (< ~1000 km²) OR around a major city's
        // urban-core `anchor_center` (clamped to <= 0.16° radius so megacity municipalities like
        // Beijing/Moscow/Tokyo/Sydney still resolve native-script streets & POIs!).
        let has_major_city_anchor = all_ents
            .iter()
            .any(|e| e.layer == Layer::Locality && e.popularity >= 0.70);
        if !has_strong_exact_hit
            && !is_po_box
            && (interp.focus.area_steradians() < 2.5e-5 || has_major_city_anchor)
        {
            let rescue_center = anchor_center.or(focus_center);
            if let Some(mut rescued) = try_focus_scoped_lazy_amr_rescue(
                reader,
                tokens,
                interp,
                amrs,
                &entities_per_amr,
                &all_ents,
                &unmapped_house_nums,
                &query_postcodes,
                rescue_center,
                focus_point,
                profile,
                exact_amr_token_mask,
                meaningful_token_count,
                dropped_zip_penalty,
                include_features,
                &matched_attrs,
                unit_mask,
            )? {
                if rescued.housenumber.is_some() && rescued.unit.is_none() {
                    rescued.unit = address_unit_display.clone();
                }
                raw_results.push(rescued);
                continue;
            }
        }

        // Otherwise, select the most specific primary entity (or top nearby distinct entities for
        // focused single-AMR ambiguous queries like `"Main Street"` or `"Starbucks"`).
        let select_center = if interp.amr_indices.len() == 1 && focus_point.is_some() {
            focus_point
        } else {
            anchor_center
        };
        let primary_candidates: Vec<&EntityRecord> =
            if interp.amr_indices.len() == 1 && focus_point.is_some() && limit > 1 {
                select_top_entities_single_amr(
                    &entities_per_amr[0],
                    &amrs[interp.amr_indices[0]].attr.norm,
                    select_center,
                    !unmapped_house_nums.is_empty(),
                    limit.min(8),
                )
            } else {
                vec![select_primary_entity(
                    &entities_per_amr,
                    &interp.amr_indices,
                    amrs,
                    select_center,
                    !unmapped_house_nums.is_empty(),
                )]
            };
        let covered_tokens = interp.covered_mask.count_ones() as f64;
        let cov_ratio = (covered_tokens / meaningful_token_count).min(1.0);
        let avg_text = avg_text_score(&interp.amr_indices, amrs);
        for primary in primary_candidates {
        let is_overture_poi = primary.source == Source::Overture && !is_container_layer(primary.layer);
        let overture_tiebreak = if is_overture_poi { 0.25 } else { 0.0 };
        let is_iata_query_tokens = (tokens.len() == 1
            && tokens[0].len() == 3
            && tokens[0].bytes().all(|b| b.is_ascii_alphabetic()))
            || (tokens.len() == 2
                && tokens[0].len() == 3
                && tokens[0].bytes().all(|b| b.is_ascii_alphabetic())
                && tokens[1] == "airport");
        let is_single_admin = interp.amr_indices.len() == 1
            && cov_ratio >= 0.95
            && is_container_layer(primary.layer);
        let is_iata_airport_hit = is_iata_query_tokens
            && matches!(primary.layer, Layer::Landmark | Layer::Campus)
            && primary.popularity >= 0.45
            && {
                let ln = primary.name.to_lowercase();
                ln.contains("airport")
                    || ln.contains("aeroport")
                    || ln.contains("aéroport")
                    || ln.contains("aeropuerto")
                    || ln.contains("aeroporto")
                    || ln.contains("flughafen")
                    || ln.contains("luchthaven")
                    || ln.contains("аэропорт")
                    || ln.contains("空港")
                    || ln.contains("机场")
                    || ln.contains("공항")
            };
        let is_generic_airport_locality = is_iata_query_tokens
            && is_container_layer(primary.layer)
            && interp
                .amr_indices
                .iter()
                .all(|&i| amrs[i].attr.norm == "airport");
        // For bare single-attribute admin queries (e.g. `"Paris"`, `"London"`) or 3-letter IATA
        // airport codes (`"SFO"`, `"LHR"`, `"WLG"`, `"BIO airport"`), use a neutral compactness
        // area and emphasize prominence so tiny hamlets never outrank global metropolises/airports.
        let eff_focus_area = if is_single_admin || is_iata_airport_hit {
            1e-6
        } else {
            interp.focus.area_steradians()
        };
        let single_admin_pop_boost = if is_generic_airport_locality {
            -4.5
        } else if is_iata_airport_hit {
            primary.popularity * 1.15 + 1.45 + if tokens.len() == 2 { 2.5 } else { 0.0 }
        } else if is_single_admin {
            primary.popularity * 1.10
        } else {
            0.0
        };
        // When falling back to a bare Street centerline WITHOUT a resolved house number, if the
        // interpretation also matched a fine unit-level postcode (UK `AB11 6DB` / `RG22 4ES`,
        // Canada `V6H 3J9`, Netherlands `2012ST`), project onto the street near that postcode
        // (or snap to the ~50-100m unit postcode centroid) rather than returning a 1-5km-off
        // street midpoint!
        let (mut out_lat, mut out_lon) = (primary.lat, primary.lon);
        if primary.layer == Layer::Street {
            if let Some((snap_lat, snap_lon)) = snap_street_to_micro_postcode(
                primary,
                &interp.amr_indices,
                &entities_per_amr,
                amrs,
                &all_ents,
            ) {
                out_lat = snap_lat;
                out_lon = snap_lon;
            }
        }
        let fuzzy_dropped_zip_penalty =
            if avg_text < 0.96 && query_zip_mask != 0 && (interp.covered_mask & query_zip_mask) == 0
            {
                2.5
            } else {
                0.0
            };
        // Penalize non-rooftop fallbacks that dropped (or only covered the broad outward prefix of)
        // an exact ~50-100m unit postcode (`GL54 3EZ` -> `GL54`, `T6B2K4` -> Beaumont, `L9S 3T2` -> Essa),
        // or bare unnumbered Streets that dropped an exact 5-digit postcode and landed > 12 km away
        // (`Lahnstraße, Euskirchen 53879` vs `45478` Mülheim an der Ruhr 87 km away!).
        let fine_zip_drop_penalty = if fine_unit_zip_mask != 0
            && (interp.covered_mask & fine_unit_zip_mask) != fine_unit_zip_mask
        {
            2.6
        } else {
            0.0
        };
        let far_street_zip_drop_penalty = if primary.layer == Layer::Street
            && exact_zip_centers.iter().any(|&(zmask, zla, zlo)| {
                (interp.covered_mask & zmask) == 0
                    && haversine_meters(out_lat, out_lon, zla, zlo) > 25_000.0
            }) {
            3.2
        } else {
            0.0
        };
        let bare_two_letter_street_penalty = if primary.layer == Layer::Street
            && unmapped_house_nums.is_empty()
            && primary.name.trim().len() == 2
            && primary.name.trim().bytes().all(|b| b.is_ascii_alphabetic())
        {
            3.0
        } else {
            0.0
        };
        // When a query with no house number and no street suffix falls back to a street matched
        // only by stripping `"Street"`/`"Road"` (e.g. `"Click Software, Melbourne, Australia"` ->
        // `"Melbourne Street, Newcastle-Maitland"` instead of `"Melbourne, Victoria"`), demote it
        // beneath real cities/localities!
        let bare_suffix_stripped_street_penalty = if primary.layer == Layer::Street
            && unmapped_house_nums.is_empty()
        {
            let prim_norm = normalize_attribute(&primary.name);
            let matched_via_bare_name = interp
                .amr_indices
                .iter()
                .zip(entities_per_amr.iter())
                .any(|(&ai, grp)| {
                    grp.iter().any(|e| e.entity_id == primary.entity_id)
                        && !attr_has_street_suffix(&amrs[ai].attr.norm)
                        && amrs[ai].attr.norm != prim_norm
                });
            if matched_via_bare_name { 2.5 } else { 0.0 }
        } else {
            0.0
        };
        let out_of_admin_poly_penalty = if !is_container_layer(primary.layer)
            && is_outside_matched_admin_polygon(&all_ents, out_lat, out_lon)
        {
            3.5
        } else {
            0.0
        };
        let city_state_placeholder_penalty = if is_overture_city_state_placeholder_ent(primary) {
            2.5
        } else {
            0.0
        };
        let heuristic = compute_score(
            cov_ratio,
            avg_text,
            primary.layer.specificity_weight(),
            primary.popularity,
            eff_focus_area,
            0.0,
            0.0,
            focus_point,
            (out_lat, out_lon),
        ) + single_admin_pop_boost
            - dropped_zip_penalty
            - fuzzy_dropped_zip_penalty
            - fine_zip_drop_penalty
            - far_street_zip_drop_penalty
            - bare_two_letter_street_penalty
            - bare_suffix_stripped_street_penalty
            - out_of_admin_poly_penalty
            - city_state_placeholder_penalty
            - overture_tiebreak;
        let feats = build_rank_features(
            covered_tokens,
            meaningful_token_count,
            &interp.amr_indices,
            amrs,
            None,
            primary.layer.specificity_weight(),
            primary.popularity,
            eff_focus_area,
            None,
            false,
            false,
            false,
            0.0,
            dropped_zip_penalty > 0.0,
            is_overture_poi,
            focus_point,
            (primary.lat, primary.lon),
            !unmapped_house_nums.is_empty(),
        );
        let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
        score += profile_score_adjustment(
            profile,
            primary.layer,
            None,
            false,
            false,
            false,
            primary.popularity,
            0.0,
            cov_ratio,
            !unmapped_house_nums.is_empty(),
        );
        let (matched_tokens, unmatched_tokens, conflicting_tokens) =
            compute_token_diagnostics(tokens, interp.covered_mask, exact_amr_token_mask, unit_mask);
        let mut match_level = classify_match_level(
            primary.layer,
            None,
            false,
            false,
            !unmatched_tokens.is_empty() || !unmapped_house_nums.is_empty(),
        );
        let mut ent_unit: Option<String> = None;
        if is_po_box && matches!(primary.layer, Layer::PostalCode | Layer::Locality) {
            match_level = "po_box".to_string();
            ent_unit = po_box_display.clone();
        }

        let label = format_entity_label(reader, primary, &all_ents)?;
        let (ent_bbox, ent_geom) = entity_container_bounds(primary);
        raw_results.push(SearchResult {
            entity_id: primary.entity_id,
            source: primary.source,
            layer: primary.layer,
            source_id: primary.source_id.clone(),
            name: primary.name.clone(),
            label,
            lat: out_lat,
            lon: out_lon,
            score,
            confidence,
            match_type: "entity".to_string(),
            match_level,
            housenumber: None,
            unit: ent_unit,
            apn: None,
            parcel_geometry: None,
            matched_attributes: matched_attrs.clone(),
            matched_tokens,
            unmatched_tokens,
            conflicting_tokens,
            rank_features: include_features.then(|| feats.to_array().to_vec()),
            bbox: ent_bbox,
            polygon: None,
            geometry: ent_geom,
            zoom: None,
        });
        }
    }

    apply_intra_shard_grounding_guard(&mut raw_results);
    raw_results.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.entity_id.cmp(&b.entity_id))
            .then_with(|| a.name.cmp(&b.name))
    });

    // Deduplicate results pointing to the same entity/address or nearly identical place.
    let mut final_results: Vec<SearchResult> = Vec::with_capacity(limit);
    for cand in raw_results {
        let is_dup = final_results.iter().any(|existing| {
            (existing.entity_id == cand.entity_id && existing.housenumber == cand.housenumber)
                || (existing.name.eq_ignore_ascii_case(&cand.name)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 150.0)
        });
        if !is_dup {
            final_results.push(cand);
            if final_results.len() >= limit {
                break;
            }
        }
    }

    // Enrich top-K fine-grained results whose label lacks enclosing city/postcode/region context
    // (e.g. postcode-only queries `"4865 Mission St 94112"` -> `"4865 Mission Street, San Francisco, 94112, CA"`
    // or bare landmarks `"Eiffel Tower"` -> `"Eiffel Tower, Paris, Île-de-France"`).
    for res in &mut final_results {
        if matches!(
            res.layer,
            Layer::Address
                | Layer::Parcel
                | Layer::Street
                | Layer::Venue
                | Layer::Landmark
                | Layer::Campus
        ) {
            let parts: Vec<&str> = res.label.split(", ").collect();
            let has_enough_parts = parts.len() >= 4;
            let has_postcode_part = parts.iter().skip(1).any(|p| {
                let compact: String = p.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                (4..=8).contains(&compact.len()) && compact.bytes().any(|b| b.is_ascii_digit())
            });
            if !has_enough_parts {
                if let Ok((hier, _)) =
                    crate::reverse::resolve_admin_hierarchy(reader, res.lat, res.lon)
                {
                    let mut enriched: Vec<String> =
                        parts.into_iter().map(|s| s.to_string()).collect();
                    let contains_ci = |list: &[String], val: &str| -> bool {
                        let vn = normalize_attribute(val);
                        let stripped_val = strip_lga_wrapper(&vn);
                        list.iter().any(|p| {
                            if p.eq_ignore_ascii_case(val) {
                                return true;
                            }
                            let pn = normalize_attribute(p);
                            !vn.is_empty()
                                && (pn == vn
                                    || (!stripped_val.is_empty()
                                        && (pn == stripped_val || strip_lga_wrapper(&pn) == stripped_val)))
                        })
                    };
                    // Prefer true suburb (`Macrohood`) over regional LGA wrappers like
                    // `"Central Coast Council"` or `"City of Melbourne"` when enriching labels.
                    let chosen_loc = match (hier.locality.as_deref(), hier.macrohood.as_deref()) {
                        (Some(loc), Some(mac)) if is_lga_council_name(loc) => Some(mac),
                        (Some(loc), _) => Some(loc),
                        (None, Some(mac)) => Some(mac),
                        (None, None) => None,
                    };
                    if let Some(loc) = chosen_loc {
                        if !contains_ci(&enriched, loc) {
                            // Insert enclosing locality right after the base name when missing
                            // (e.g. `"4865 Mission Street, 94112, California"` ->
                            // `"4865 Mission Street, San Francisco, 94112, California"`).
                            enriched.insert(1, loc.to_string());
                        }
                    }
                    if !has_postcode_part {
                        if let Some(pc) = hier.postalcode.as_deref() {
                            if !contains_ci(&enriched, pc) {
                                enriched.push(pc.to_string());
                            }
                        }
                    }
                    if enriched.len() <= 3 {
                        if let Some(reg) = hier.region.as_deref() {
                            if !contains_ci(&enriched, reg) {
                                enriched.push(reg.to_string());
                            }
                        }
                    }
                    res.label = enriched.join(", ");
                }
            }
        }
    }

    Ok(final_results)
}

