use std::collections::{HashMap, HashSet};

use anyhow::Result;
use geo::{Contains, Coord, Geometry, LineString, Point};
use serde::{Deserialize, Serialize};
use texspace_index::{EntityRecord, HouseMatchKind, HouseNumberResolution, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, haversine_meters, Footprint};
use texspace_text::{
    is_numeric_like, is_stopword, normalize_attribute, normalize_housenumber, SubPremise,
};

use crate::ranker::{score_and_calibrate, RankFeatures};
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
                if interp.focus.area_steradians() > 5.0e-5 {
                    let local_cap = texspace_spatial::cover_point(fla, flo, 60_000.0, 12);
                    let local_focus = interp.focus.galloping_intersect(&local_cap);
                    if !local_focus.is_empty() {
                        eids = reader.lookup_entities_for_attr_focus(
                            amr.attr.attr_id,
                            &local_focus,
                            32,
                        )?;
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
                    ) - dropped_zip_penalty;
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
                    let (matched_tokens, unmatched_tokens, conflicting_tokens) =
                        compute_token_diagnostics(tokens, interp.covered_mask, exact_amr_token_mask, unit_mask);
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
            let match_level = classify_match_level(
                layer,
                Some(hit.kind),
                hit.building_snapped,
                false,
                !unmatched_tokens.is_empty(),
            );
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
                match_type: hit.kind.as_str().to_string(),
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
        let is_single_admin = interp.amr_indices.len() == 1 && is_container_layer(primary.layer);
        let is_iata_airport_hit = interp.amr_indices.len() == 1
            && matches!(primary.layer, Layer::Landmark | Layer::Campus)
            && tokens.len() == 1
            && tokens[0].len() == 3
            && tokens[0].bytes().all(|b| b.is_ascii_alphabetic())
            && primary.popularity >= 0.80
            && {
                let ln = primary.name.to_ascii_lowercase();
                ln.contains("airport") || ln.contains("aeroport") || ln.contains("flughafen")
            };
        // For bare single-attribute admin queries (e.g. `"Paris"`, `"London"`) or 3-letter IATA
        // airport codes (`"SFO"`, `"LHR"`), use a neutral compactness area and emphasize prominence
        // so tiny hamlets never outrank global metropolises, and landmarks never hijack city names.
        let eff_focus_area = if is_single_admin || is_iata_airport_hit {
            1e-6
        } else {
            interp.focus.area_steradians()
        };
        let single_admin_pop_boost = if is_single_admin {
            primary.popularity * 1.10
        } else if is_iata_airport_hit {
            primary.popularity * 1.10 + 0.55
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
        });
        }
    }

    apply_intra_shard_grounding_guard(&mut raw_results);
    raw_results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));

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
            // Multi-scale proximity curve: strong metro decay (25 km half-distance) plus smooth
            // regional/continental ordering (400 km half-distance) so ambiguous matches sort by
            // proximity from local -> regional -> distant without overriding explicit remote hits.
            0.85 / (1.0 + dist_km / 25.0) + 0.65 / (1.0 + dist_km / 400.0)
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

pub(crate) fn is_unit_designator(tok: &str) -> bool {
    matches!(
        tok,
        "suite"
            | "ste"
            | "apt"
            | "apartment"
            | "unit"
            | "fl"
            | "floor"
            | "level"
            | "lvl"
            | "shop"
            | "flat"
            | "room"
            | "rm"
            | "bldg"
            | "building"
    )
}

fn is_lga_council_name(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.starts_with("city of ")
        || low.starts_with("town of ")
        || low.starts_with("shire of ")
        || low.starts_with("municipality of ")
        || low.starts_with("london borough of ")
        || low.ends_with(" council")
        || low.ends_with(" shire")
}

fn strip_lga_wrapper(norm: &str) -> &str {
    for pfx in [
        "city of ",
        "town of ",
        "shire of ",
        "municipality of ",
        "london borough of ",
        "royal borough of ",
    ] {
        if let Some(rest) = norm.strip_prefix(pfx) {
            return rest.trim();
        }
    }
    for suf in [" city council", " shire council", " regional council", " council"] {
        if let Some(rest) = norm.strip_suffix(suf) {
            return rest.trim();
        }
    }
    norm
}

fn is_house_number_prefix(tokens: &[String], idx: usize) -> bool {
    if matches!(tokens[idx].as_str(), "號" | "号")
        && idx > 0
        && is_numeric_like(&tokens[idx - 1])
    {
        return true;
    }
    matches!(tokens[idx].as_str(), "no" | "nr" | "d")
        && tokens
            .get(idx + 1)
            .is_some_and(|t| is_numeric_like(t))
}

fn is_trailing_admin_qualifier(tokens: &[String], idx: usize, covered_mask: u64) -> bool {
    if idx == 0 || (idx - 1) >= 64 || (covered_mask & (1u64 << (idx - 1))) == 0 {
        return false;
    }
    matches!(
        tokens[idx].as_str(),
        "prefecture" | "region" | "province" | "municipality" | "oblast"
    )
}

fn is_zip_plus4_extension(tokens: &[String], idx: usize) -> bool {
    if idx < 2 {
        return false;
    }
    let tok = &tokens[idx];
    tok.len() == 4
        && tok.bytes().all(|b| b.is_ascii_digit())
        && is_likely_zip_token(tokens, idx - 1, &tokens[idx - 1])
}

fn count_meaningful_tokens(tokens: &[String], unit_mask: u64) -> usize {
    let mut count = 0usize;
    let mut skip_next = false;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) != 0 {
            skip_next = false;
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if is_unit_designator(tok) {
            skip_next = true;
            continue;
        }
        if is_house_number_prefix(tokens, idx) || is_zip_plus4_extension(tokens, idx) {
            continue;
        }
        if !is_stopword(tok) {
            count += 1;
        }
    }
    count
}

pub(crate) fn is_directional(tok: &str) -> bool {
    matches!(tok, "n" | "s" | "e" | "w" | "ne" | "nw" | "se" | "sw")
}

/// Heuristic to recognize a 5-digit US ZIP code even inside a shard that does not contain that
/// ZIP (e.g. Hawaii ZIP `96782` when scoring California shard candidates). Avoids treating a
/// leading 5-digit house number like `"12032 W Tiara St"` as a ZIP code.
fn is_likely_zip_token(tokens: &[String], idx: usize, tok: &str) -> bool {
    if tok.len() != 5 || !tok.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    if idx > 0
        && (is_unit_designator(&tokens[idx - 1])
            || matches!(
                tokens[idx - 1].as_str(),
                "rd" | "hwy" | "rt" | "sr" | "cr" | "us" | "county" | "state" | "fm" | "rm"
            ))
    {
        return false;
    }
    // Trailing token (`"... CA 94112"`, `"... HI 96782"`) or preceded by a 2-letter state code
    if idx + 1 == tokens.len() && idx >= 2 {
        return true;
    }
    if idx > 0 && tokens[idx - 1].len() == 2 && tokens[idx - 1].chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    // Any 5-digit numeric token at `idx >= 2` (trailing ZIP or European/LatAm postcode before city)
    // is a postal code rather than a leading house number.
    if idx >= 2 {
        return true;
    }
    false
}

/// Detect a leading building house-number range right before a street (`"12–16 Via Neri di Bicci"`,
/// `"100-104 Main St"`), returning `(range_str, end_num_str, end_tok_idx)`.
fn parse_adjacent_house_range(
    tokens: &[String],
    tok_idx: usize,
    street_sub: &texspace_text::Subsequence,
) -> Option<(String, String, usize)> {
    if tok_idx + 2 != street_sub.start {
        return None;
    }
    let a = tokens.get(tok_idx)?;
    let b = tokens.get(tok_idx + 1)?;
    if !is_numeric_like(a) || !is_numeric_like(b) {
        return None;
    }
    let n1: u32 = a.parse().ok()?;
    let n2: u32 = b.parse().ok()?;
    if n1 > 0 && n2 > n1 && (n2 - n1) <= 40 {
        Some((format!("{n1}-{n2}"), b.clone(), tok_idx + 1))
    } else {
        None
    }
}

/// A house number at `tok_idx` may attach to a street AMR only if it sits adjacent to the
/// street's token span (allowing one leading directional such as `"100 N Main Ave"`, one
/// split unit letter such as `"12 B Oak Dr"`, a leading range such as `"12–16 Via ..."`,
/// or a `"No."`/`"Nr."` prefix after the street such as `"Yanping Rd No. 397"`).
pub(crate) fn is_house_number_adjacent(
    tokens: &[String],
    tok_idx: usize,
    street_sub: &texspace_text::Subsequence,
) -> bool {
    let end = street_sub.start + street_sub.len;
    if tok_idx + 1 == street_sub.start || tok_idx == end {
        return true;
    }
    if tok_idx == end + 1
        && tokens
            .get(end)
            .is_some_and(|t| matches!(t.as_str(), "no" | "nr" | "d"))
    {
        return true;
    }
    if tok_idx + 2 == street_sub.start
        && tokens.get(tok_idx + 1).is_some_and(|t| {
            is_directional(t.as_str())
                || is_single_unit_letter(t.as_str())
                || is_housenumber_modifier(t.as_str())
        })
    {
        return true;
    }
    if parse_adjacent_house_range(tokens, tok_idx, street_sub).is_some() {
        return true;
    }
    false
}

pub(crate) fn is_housenumber_modifier(tok: &str) -> bool {
    matches!(tok, "bis" | "ter" | "quater")
}

pub(crate) fn is_single_unit_letter(tok: &str) -> bool {
    tok.len() == 1 && tok.as_bytes()[0].is_ascii_alphabetic() && !is_directional(tok)
}

pub(crate) fn effective_housenumber_for_street(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_sub: &texspace_text::Subsequence,
) -> (String, usize) {
    if tok_idx + 2 == street_sub.start {
        if let Some(mid) = tokens.get(tok_idx + 1) {
            let hn_pure_digits = !hn.is_empty() && hn.bytes().all(|b| b.is_ascii_digit());
            if (hn_pure_digits && is_single_unit_letter(mid.as_str()))
                || is_housenumber_modifier(mid.as_str())
            {
                return (format!("{hn}{mid}"), 1);
            }
        }
    }
    (hn.to_string(), 0)
}

pub(crate) fn canonical_dir_str(tok: &str) -> Option<&'static str> {
    match tok {
        "n" => Some("n"),
        "s" => Some("s"),
        "e" => Some("e"),
        "w" => Some("w"),
        "ne" => Some("ne"),
        "nw" => Some("nw"),
        "se" => Some("se"),
        "sw" => Some("sw"),
        _ => None,
    }
}

pub(crate) fn extract_street_directional(norm: &str) -> Option<&'static str> {
    let mut it = norm.split_whitespace();
    let first = it.next()?;
    let last = it.last()?; // requires >= 2 tokens
    canonical_dir_str(first).or_else(|| canonical_dir_str(last))
}

/// Extract an explicit directional from the street subsequence or 1 token immediately before/after it.
/// Returns `(directional, true_if_outside_subseq)`.
fn extract_query_directional(
    tokens: &[String],
    street_sub: &texspace_text::Subsequence,
) -> (Option<&'static str>, bool) {
    let end = (street_sub.start + street_sub.len).min(tokens.len());
    let slice = &tokens[street_sub.start..end];
    if slice.len() >= 2 {
        if let Some(d) = canonical_dir_str(&slice[0]) {
            return (Some(d), false);
        }
        if let Some(d) = canonical_dir_str(&slice[slice.len() - 1]) {
            return (Some(d), false);
        }
    }
    if street_sub.start > 0 {
        if let Some(d) = canonical_dir_str(&tokens[street_sub.start - 1]) {
            return (Some(d), true);
        }
    }
    if let Some(after) = tokens.get(end) {
        if let Some(d) = canonical_dir_str(after) {
            return (Some(d), true);
        }
    }
    (None, false)
}

fn are_opposite_directionals(a: &str, b: &str) -> bool {
    matches!(
        (a, b),
        ("n", "s")
            | ("s", "n")
            | ("e", "w")
            | ("w", "e")
            | ("ne", "sw")
            | ("sw", "ne")
            | ("nw", "se")
            | ("se", "nw")
    )
}

/// Post-TEXSPACE directional concordance score adjustment (`W` vs `E`, `N` vs `S`).
pub(crate) fn directional_concordance_adjust(q_dir: Option<&str>, street_dir: Option<&str>) -> f64 {
    match (q_dir, street_dir) {
        (Some(q), Some(s)) if q == s => 0.9,
        (Some(q), Some(s)) if are_opposite_directionals(q, s) => -3.2,
        (Some(_), Some(_)) => -2.0,
        (Some(_), None) => -0.3,
        (None, _) => 0.0,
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


/// Detect hyphenated block/zone-number house prefixes (Queens NYC `"31-13"` -> `"3113"`,
/// `"126-08"` -> `"12608"`, Hawaii `"98-1234"` -> `"981234"`) covering both tokens.
pub(crate) fn try_hyphenated_zone_prefix(
    tokens: &[String],
    tok_idx: usize,
    effective_hn: &str,
    covered_mask: u64,
) -> Option<(String, usize)> {
    if tok_idx == 0 {
        return None;
    }
    let prev_idx = tok_idx - 1;
    if prev_idx < 64 && (covered_mask & (1u64 << prev_idx)) != 0 {
        return None;
    }
    if prev_idx > 0 && is_unit_designator(&tokens[prev_idx - 1]) {
        return None;
    }
    let prev = &tokens[prev_idx];
    let prev_is_zone = (1..=3).contains(&prev.len()) && prev.chars().all(|c| c.is_ascii_digit());
    let hn_digits = effective_hn
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .count();
    if !prev_is_zone || !(2..=4).contains(&hn_digits) {
        return None;
    }
    // Never concatenate a 1-digit + 2-digit ascending same-parity building range (`2-40` -> `"240"`).
    if prev.len() == 1 && hn_digits <= 2 && !effective_hn.starts_with('0') {
        if let (Ok(n1), Ok(n2)) = (prev.parse::<u32>(), effective_hn[..hn_digits].parse::<u32>()) {
            if n2 > n1 && (n1 % 2 == n2 % 2) {
                return None;
            }
        }
    }
    Some((format!("{prev}{effective_hn}"), prev_idx))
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

fn extract_unmapped_house_numbers(tokens: &[String], covered_mask: u64) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx >= 64 || (covered_mask & (1u64 << idx)) != 0 {
            continue;
        }
        // Skip unit/suite numbers preceded by "suite", "apt", "unit", "ste", "floor", "room", "bldg",
        // and skip US ZIP+4 trailing 4-digit extensions (`78704-7188`).
        if (idx > 0 && is_unit_designator(&tokens[idx - 1])) || is_zip_plus4_extension(tokens, idx) {
            continue;
        }
        let norm = normalize_housenumber(tok);
        let b = norm.as_bytes();
        // Midwest US grid house numbers (`W5826`, `N1234`, `S450` at leading token `idx == 0`).
        let is_midwest_grid_hn = idx == 0
            && (3..=6).contains(&b.len())
            && matches!(b[0], b'n' | b's' | b'e' | b'w')
            && b[1..].iter().all(|c| c.is_ascii_digit());
        if is_midwest_grid_hn {
            out.push((idx, norm));
            continue;
        }
        let leading_val: i64 = norm
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        if leading_val <= 0 {
            continue;
        }
        let alpha_cnt = norm.chars().filter(|c| c.is_ascii_alphabetic()).count();
        let mostly_digits = is_numeric_like(&norm)
            || (norm.len() <= 6 && alpha_cnt <= 1)
            // Russian/Slavic corpus/building house numbers (`88k4s3`, `15k1s2`) ending in a digit.
            || (norm.len() <= 8
                && alpha_cnt <= 2
                && b.last().is_some_and(|c| c.is_ascii_digit())
                && !texspace_text::is_international_postal_token(&norm));
        if mostly_digits {
            out.push((idx, norm));
        }
    }
    out
}

fn select_top_entities_single_amr<'a>(
    group: &'a [EntityRecord],
    attr_norm: &str,
    focus_center: Option<(f64, f64)>,
    has_house_number: bool,
    max_take: usize,
) -> Vec<&'a EntityRecord> {
    if group.is_empty() || max_take == 0 {
        return Vec::new();
    }
    let has_suffix = attr_has_street_suffix(attr_norm);
    let has_admin_or_place = group.iter().any(|e| {
        matches!(
            e.layer,
            Layer::Country
                | Layer::Region
                | Layer::County
                | Layer::Locality
                | Layer::Macrohood
                | Layer::Neighbourhood
                | Layer::PostalCode
                | Layer::Campus
                | Layer::Landmark
        )
    });
    let has_admin_division = group.iter().any(|e| {
        matches!(
            e.source,
            Source::Wof | Source::Overture | Source::Geonames
        ) && matches!(
            e.layer,
            Layer::Country
                | Layer::Region
                | Layer::County
                | Layer::Locality
                | Layer::Macrohood
                | Layer::Neighbourhood
        )
    });
    let has_exact_name_admin = group.iter().any(|e| {
        matches!(
            e.source,
            Source::Wof | Source::Overture | Source::Geonames
        ) && matches!(
            e.layer,
            Layer::Country
                | Layer::Region
                | Layer::County
                | Layer::Locality
                | Layer::Macrohood
                | Layer::Neighbourhood
        ) && normalize_attribute(&e.name) == *attr_norm
    });
    let has_canonical_poi = group.iter().any(|e| {
        e.source != Source::Overture
            && matches!(e.layer, Layer::Campus | Layer::Landmark | Layer::Venue)
    });

    let mut scored: Vec<(&'a EntityRecord, f64)> = group
        .iter()
        .map(|e| {
            let mut s = intra_amr_entity_score(
                e,
                attr_norm,
                focus_center,
                !has_house_number && !has_suffix && has_admin_or_place,
                has_admin_division,
                has_exact_name_admin,
                has_canonical_poi,
            );
            if let Some((fla, flo)) = focus_center {
                let d_km = haversine_meters(e.lat, e.lon, fla, flo) / 1000.0;
                s += 0.85 / (1.0 + d_km / 25.0) + 0.65 / (1.0 + d_km / 400.0);
            }
            (e, s)
        })
        .collect();
    scored.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));

    let best_score = scored[0].1;
    let mut picked: Vec<&'a EntityRecord> = Vec::with_capacity(max_take);
    for (ent, sc) in scored {
        if picked.len() >= max_take {
            break;
        }
        if !picked.is_empty() && sc + 3.0 < best_score {
            break;
        }
        let is_dup = picked.iter().any(|ex| {
            ex.entity_id == ent.entity_id
                || (ex.name.eq_ignore_ascii_case(&ent.name)
                    && haversine_meters(ex.lat, ex.lon, ent.lat, ent.lon) < 150.0)
        });
        if !is_dup {
            picked.push(ent);
        }
    }
    picked
}

fn select_primary_entity<'a>(
    entities_per_amr: &'a [Vec<EntityRecord>],
    amr_indices: &[usize],
    amrs: &[Amr],
    focus_center: Option<(f64, f64)>,
    has_house_number: bool,
) -> &'a EntityRecord {
    // First pick the best representative entity within each AMR group.
    // Within a single AMR (e.g. `"pasadena"` or `"california"`), an obscure bare single-word
    // Street without a street suffix must NOT shadow a prominent Locality/Region/Landmark
    // sharing the exact same attribute when there is no house number in the query.
        let mut reps: Vec<(&'a EntityRecord, f64)> = Vec::with_capacity(entities_per_amr.len());
    for (group, &amr_idx) in entities_per_amr.iter().zip(amr_indices.iter()) {
        if group.is_empty() {
            continue;
        }
        let attr_norm = &amrs[amr_idx].attr.norm;
        let amr_area_sr = amrs[amr_idx].attr.footprint.area_steradians();
        let has_suffix = attr_has_street_suffix(attr_norm);
        let has_admin_or_place = group.iter().any(|e| {
            matches!(
                e.layer,
                Layer::Country
                    | Layer::Region
                    | Layer::County
                    | Layer::Locality
                    | Layer::Macrohood
                    | Layer::Neighbourhood
                    | Layer::PostalCode
                    | Layer::Campus
                    | Layer::Landmark
            )
        });
        let has_admin_division = group.iter().any(|e| {
            matches!(
                e.source,
                Source::Wof | Source::Overture | Source::Geonames
            ) && matches!(
                e.layer,
                Layer::Country
                    | Layer::Region
                    | Layer::County
                    | Layer::Locality
                    | Layer::Macrohood
                    | Layer::Neighbourhood
            )
        });
        let has_exact_name_admin = group.iter().any(|e| {
            matches!(
                e.source,
                Source::Wof | Source::Overture | Source::Geonames
            ) && matches!(
                e.layer,
                Layer::Country
                    | Layer::Region
                    | Layer::County
                    | Layer::Locality
                    | Layer::Macrohood
                    | Layer::Neighbourhood
            ) && normalize_attribute(&e.name) == *attr_norm
        });
        let has_canonical_poi = group.iter().any(|e| {
            e.source != Source::Overture
                && matches!(e.layer, Layer::Campus | Layer::Landmark | Layer::Venue)
        });
        let best_in_group = group
            .iter()
            .max_by(|a, b| {
                let sa = intra_amr_entity_score(
                    a,
                    attr_norm,
                    focus_center,
                    !has_house_number && !has_suffix && has_admin_or_place,
                    has_admin_division,
                    has_exact_name_admin,
                    has_canonical_poi,
                );
                let sb = intra_amr_entity_score(
                    b,
                    attr_norm,
                    focus_center,
                    !has_house_number && !has_suffix && has_admin_or_place,
                    has_admin_division,
                    has_exact_name_admin,
                    has_canonical_poi,
                );
                sa.total_cmp(&sb)
            })
            .expect("group is non-empty");
        reps.push((best_in_group, amr_area_sr));
    }

    // Then choose the most specific primary entity across the distinct AMRs.
    // When two distinct AMRs are both equal-layer admin containers (e.g. `東京都` 1,960 km² +
    // `渋谷区` 15 km², both `Locality`), prefer the smaller-footprint child ward/district!
    let multi_container = reps.len() >= 2 && reps.iter().all(|(e, _)| is_container_layer(e.layer));
    reps.into_iter()
        .max_by(|(a, area_a), (b, area_b)| {
            let mut sa = entity_selection_score(a, focus_center);
            let mut sb = entity_selection_score(b, focus_center);
            if multi_container {
                sa -= area_a.max(1e-10).ln() * 0.45;
                sb -= area_b.max(1e-10).ln() * 0.45;
            }
            sa.total_cmp(&sb)
        })
        .expect("entities_per_amr has at least one entity")
        .0
}

pub(crate) fn attr_has_street_suffix(attr_norm: &str) -> bool {
    attr_norm
        .split_whitespace()
        .last()
        .is_some_and(texspace_text::is_bare_street_affix)
}

fn intra_amr_entity_score(
    ent: &EntityRecord,
    attr_norm: &str,
    focus_center: Option<(f64, f64)>,
    demote_bare_street: bool,
    has_wof_admin: bool,
    has_exact_name_admin: bool,
    has_canonical_poi: bool,
) -> f64 {
    let mut base = entity_selection_score(ent, focus_center);
    if demote_bare_street && ent.layer == Layer::Street {
        // Demote obscure bare-word alleys named after a city/state (e.g. street "Pasadena")
        // beneath the city/state itself while leaving real named streets unaffected when no
        // admin place shares the same attribute.
        base -= 5.0;
    }
    if has_wof_admin && !is_container_layer(ent.layer) {
        if ent.source == Source::Overture {
            // Never let an Overture POI named after a city/state shadow the canonical
            // Locality/Region within the same AMR.
            base -= 5.5;
        } else if ent.source == Source::Geonames
            && (has_exact_name_admin || normalize_attribute(&ent.name) != attr_norm)
        {
            // Never let a GeoNames landmark shadow a city/region literally named `attr_norm`
            // (e.g. `"Manchester"` city vs a same-name GeoNames station/landmark), while keeping
            // shortcode-only conflicts like IATA airport `"SFO"` vs region shortcode `"SFO"` intact.
            base -= 5.5;
        }
    }
    if has_canonical_poi && ent.source == Source::Overture && !is_container_layer(ent.layer) {
        // Prefer canonical OSM/GeoNames/WOF landmarks over duplicate Overture POIs, without
        // ever penalizing Overture administrative divisions (Locality/Region/Country).
        base -= 2.0;
    }
    base
}

fn entity_selection_score(ent: &EntityRecord, focus_center: Option<(f64, f64)>) -> f64 {
    let dist_penalty = match focus_center {
        Some((fla, flo)) => {
            let d_km = haversine_meters(ent.lat, ent.lon, fla, flo) / 1000.0;
            (d_km / 10.0).min(3.5) * 0.35
        }
        None => 0.0,
    };
    // Specificity strictly dominates enclosing container popularity so a matched
    // Landmark / Neighbourhood / Macrohood / Street is never overshadowed by its parent city.
    ent.layer.specificity_weight() * 10.0 + ent.popularity * 0.8 - dist_penalty
}

/// Find the closest crossing/approach point between two sets of candidate Street entities.
fn find_best_street_intersection<'a>(
    group_a: &[&'a EntityRecord],
    group_b: &[&'a EntityRecord],
) -> Option<(&'a EntityRecord, &'a EntityRecord, f64, f64, f64)> {
    let mut best: Option<(&'a EntityRecord, &'a EntityRecord, f64, f64, f64)> = None;
    for &ea in group_a {
        let lines_a = extract_linestrings(ea.geometry.as_ref());
        if lines_a.is_empty() {
            continue;
        }
        for &eb in group_b {
            if ea.entity_id == eb.entity_id {
                continue;
            }
            let lines_b = extract_linestrings(eb.geometry.as_ref());
            if lines_b.is_empty() {
                continue;
            }
            if let Some((la, lo, d)) = closest_point_between_lines(&lines_a, &lines_b) {
                if best.as_ref().is_none_or(|b| d < b.4) {
                    best = Some((ea, eb, la, lo, d));
                }
            }
        }
    }
    best
}

fn extract_linestrings(geom: Option<&Geometry<f64>>) -> Vec<&LineString<f64>> {
    match geom {
        Some(Geometry::LineString(ls)) => vec![ls],
        Some(Geometry::MultiLineString(mls)) => mls.0.iter().collect(),
        _ => Vec::new(),
    }
}

fn closest_point_between_lines(
    lines_a: &[&LineString<f64>],
    lines_b: &[&LineString<f64>],
) -> Option<(f64, f64, f64)> {
    let mut best_dist = f64::INFINITY;
    let mut best_coord = None;

    for ls_a in lines_a {
        for seg_a in ls_a.0.windows(2) {
            let (a1, a2) = (seg_a[0], seg_a[1]);
            for ls_b in lines_b {
                for seg_b in ls_b.0.windows(2) {
                    let (b1, b2) = (seg_b[0], seg_b[1]);
                    // Exact 2D segment intersection check first
                    if let Some(ix) = segment_intersection(a1, a2, b1, b2) {
                        return Some((ix.y, ix.x, 0.0));
                    }
                    // Otherwise track closest endpoints
                    for &(p, q) in &[(a1, b1), (a1, b2), (a2, b1), (a2, b2)] {
                        let d = haversine_meters(p.y, p.x, q.y, q.x);
                        if d < best_dist {
                            best_dist = d;
                            best_coord = Some(((p.y + q.y) * 0.5, (p.x + q.x) * 0.5));
                        }
                    }
                }
            }
        }
    }

    best_coord.map(|(la, lo)| (la, lo, best_dist))
}

fn segment_intersection(
    p1: Coord<f64>,
    p2: Coord<f64>,
    p3: Coord<f64>,
    p4: Coord<f64>,
) -> Option<Coord<f64>> {
    let d1x = p2.x - p1.x;
    let d1y = p2.y - p1.y;
    let d2x = p4.x - p3.x;
    let d2y = p4.y - p3.y;
    let denom = d1x * d2y - d1y * d2x;
    if denom.abs() < 1e-15 {
        return None;
    }
    let rx = p3.x - p1.x;
    let ry = p3.y - p1.y;
    let t = (rx * d2y - ry * d2x) / denom;
    let u = (rx * d1y - ry * d1x) / denom;
    if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
        Some(Coord {
            x: p1.x + t * d1x,
            y: p1.y + t * d1y,
        })
    } else {
        None
    }
}

pub(crate) fn format_entity_label(
    reader: &IndexReader,
    primary: &EntityRecord,
    all_ents: &[&EntityRecord],
) -> Result<String> {
    if !primary.parents.is_empty() {
        let labels = reader.fetch_wof_labels(&primary.parents)?;
        let mut parts = vec![primary.name.clone()];
        for &pid in &primary.parents {
            if let Some(lbl) = labels.get(&pid) {
                let text = if matches!(lbl.layer, Layer::Region | Layer::Country)
                    && !lbl.shortcode.is_empty()
                {
                    lbl.shortcode.clone()
                } else {
                    lbl.name.clone()
                };
                if !parts.iter().any(|p| p.eq_ignore_ascii_case(&text))
                    && lbl.layer != Layer::County
                {
                    parts.push(text);
                }
            }
        }
        return Ok(parts.join(", "));
    }
    append_context_label(reader, &primary.name, all_ents)
}

pub(crate) fn append_context_label(
    reader: &IndexReader,
    base_name: &str,
    all_ents: &[&EntityRecord],
) -> Result<String> {
    append_context_label_with_postcode(reader, base_name, all_ents, None)
}

pub(crate) fn append_context_label_with_postcode(
    reader: &IndexReader,
    base_name: &str,
    all_ents: &[&EntityRecord],
    rooftop_postcode: Option<&str>,
) -> Result<String> {
    let mut parts = vec![base_name.to_string()];
    let mut has_region = false;
    let mut has_postal = false;
    let has_local = all_ents
        .iter()
        .any(|e| matches!(e.layer, Layer::Macrohood | Layer::Locality));
    // Attach matched suburb/macrohood, locality (or county when neither is present), postalcode, and region.
    for target_layer in [
        Layer::Macrohood,
        Layer::Locality,
        Layer::County,
        Layer::PostalCode,
        Layer::Region,
    ] {
        if target_layer == Layer::County && has_local {
            continue;
        }
        if target_layer == Layer::Region && has_region {
            continue;
        }
        if let Some(ctx_ent) = all_ents.iter().find(|e| e.layer == target_layer) {
            if target_layer == Layer::Region {
                has_region = true;
            }
            if target_layer == Layer::PostalCode {
                has_postal = true;
            }
            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&ctx_ent.name)) {
                parts.push(ctx_ent.name.clone());
            }
            if target_layer == Layer::Locality && !ctx_ent.parents.is_empty() {
                let labels = reader.fetch_wof_labels(&ctx_ent.parents)?;
                for &pid in &ctx_ent.parents {
                    if let Some(lbl) = labels.get(&pid) {
                        if lbl.layer == Layer::Region && !has_region {
                            let s = if !lbl.shortcode.is_empty() {
                                lbl.shortcode.clone()
                            } else {
                                lbl.name.clone()
                            };
                            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&s)) {
                                parts.push(s);
                                has_region = true;
                            }
                        }
                    }
                }
            }
        } else if target_layer == Layer::PostalCode && !has_postal {
            // When the resolved rooftop record carries an authoritative postcode (e.g. `78732`,
            // `V6K2E1`, `11105`) and no separate PostalCode entity matched in `all_ents`,
            // include it cleanly right after Locality and before Region.
            if let Some(pc) = rooftop_postcode.map(str::trim).filter(|p| !p.is_empty()) {
                if !parts.iter().any(|p| p.eq_ignore_ascii_case(pc)) {
                    parts.push(pc.to_string());
                    has_postal = true;
                }
            }
        }
    }
    Ok(parts.join(", "))
}

/// Extract compact lowercase alphanumeric postal code candidates from normalized query tokens:
/// - US/EU 5-digit & 6-digit postcodes (`94112`, `10117`, `110001`)
/// - 4-digit postcodes (`8001`, `2160`, `1010`, `3000`) when not a lone house number
/// - Split numeric postcodes (`47-330` -> `47330`, `111 22` -> `11122`, `33933-644` -> `33933644`,
///   `100-0001` -> `1000001`, `1100-148` -> `1100148`)
/// - Alphanumeric postcodes (`SW1A 2AA` -> `sw1a2aa`, `M5V 3L9` -> `m5v3l9`, `1012 LG` -> `1012lg`)
pub(crate) fn extract_query_postcodes(tokens: &[String], unit_mask: u64) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |s: String| {
        if s.len() >= 4 && !out.contains(&s) {
            out.push(s);
        }
    };

    let numeric_tok_count = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            (i >= 64 || (unit_mask & (1u64 << i)) == 0)
                && !t.is_empty()
                && t.chars().all(|c| c.is_ascii_digit())
        })
        .count();

    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) != 0 {
            continue;
        }
        let len = tok.len();
        let all_digits = len > 0 && tok.bytes().all(|b| b.is_ascii_digit());
        let has_alpha = tok.bytes().any(|b| b.is_ascii_alphabetic());
        let has_digit = tok.bytes().any(|b| b.is_ascii_digit());

        // Single-token numeric postal codes (5–6 digits; 4 digits when disambiguated from a lone HN).
        if all_digits {
            if (5..=6).contains(&len) && (idx > 0 || tokens.len() <= 2) {
                push_unique(tok.clone());
            } else if len == 4 {
                let is_trailing = idx + 1 == tokens.len();
                let next_is_nl_letters = tokens
                    .get(idx + 1)
                    .is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_alphabetic()));
                if tokens.len() <= 2
                    || (idx > 0 && (is_trailing || numeric_tok_count >= 2 || next_is_nl_letters))
                {
                    push_unique(tok.clone());
                }
            }
        } else if (5..=8).contains(&len)
            && has_alpha
            && has_digit
            && tok.bytes().all(|b| b.is_ascii_alphanumeric())
            && (idx > 0 || tokens.len() <= 2)
        {
            // Compact alphanumeric postal codes (`sw1a2aa`, `m5v3l9`, `1012lg`, `lv1050`).
            push_unique(tok.to_ascii_lowercase());
        }

        // Adjacent 2-token international postal patterns.
        if let Some(next) = tokens.get(idx + 1) {
            let nlen = next.len();
            let next_all_digits = nlen > 0 && next.bytes().all(|b| b.is_ascii_digit());
            let next_all_alpha = nlen > 0 && next.bytes().all(|b| b.is_ascii_alphabetic());
            let next_alnum = nlen > 0 && next.bytes().all(|b| b.is_ascii_alphanumeric());

            // Dutch `1012 LG` -> `1012lg` (avoid 2-letter US state abbreviations? No, US never has
            // 4-digit ZIPs before a state — wait: "1012 CA" could be 4-digit house number? Only allow
            // if next is NOT a standalone street suffix/dir or if idx > 0 || tokens.len() <= 3).
            if all_digits
                && len == 4
                && next_all_alpha
                && nlen == 2
                && !matches!(
                    next.as_str(),
                    "st" | "rd" | "dr" | "ln" | "ct" | "pl" | "av" | "ne" | "nw" | "se" | "sw"
                )
            {
                push_unique(format!("{}{}", tok, next.to_ascii_lowercase()));
            }

            // Split numeric postcodes: PL `47 330`, SE/CZ/SK `111 22`, JP `100 0001`, PT `1100 148`,
            // BR `33933 644`, US ZIP+4 `94112 1234`.
            if all_digits && next_all_digits && (idx > 0 || tokens.len() <= 3) {
                let is_split_pc = matches!(
                    (len, nlen),
                    (2, 3) | (3, 2) | (3, 4) | (4, 3) | (5, 3) | (5, 4)
                );
                if is_split_pc {
                    push_unique(format!("{tok}{next}"));
                }
            }

            // UK (`SW1A 2AA`, `W1A 1AA`, `M1 1AE`), Canada (`M5V 3L9`), Ireland (`D02 X285`).
            if (2..=4).contains(&len)
                && has_alpha
                && has_digit
                && tok.as_bytes()[0].is_ascii_alphabetic()
                && tok.bytes().all(|b| b.is_ascii_alphanumeric())
                && (3..=4).contains(&nlen)
                && next_alnum
                && next.bytes().any(|b| b.is_ascii_digit())
                && next.bytes().any(|b| b.is_ascii_alphabetic())
            {
                push_unique(format!(
                    "{}{}",
                    tok.to_ascii_lowercase(),
                    next.to_ascii_lowercase()
                ));
            }
        }
    }

    out
}

/// Score adjustment for rooftop/address postcode concordance against query postcodes.
pub(crate) fn postcode_concordance_adjust(stored_pc: &str, query_postcodes: &[String]) -> f64 {
    if query_postcodes.is_empty() || stored_pc.is_empty() {
        return 0.0;
    }
    let stripped = stored_pc
        .split_once('-')
        .and_then(|(pfx, rest)| {
            if (1..=2).contains(&pfx.len())
                && pfx.bytes().all(|b| b.is_ascii_alphabetic())
                && rest.len() >= 4
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                Some(rest)
            } else {
                None
            }
        })
        .unwrap_or(stored_pc);
    let compact: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if compact.len() < 4 {
        return 0.0;
    }
    let matched = query_postcodes.iter().any(|p| {
        compact == *p
            || (p.len() == 5 && compact.len() > 5 && compact.starts_with(p.as_str()))
            || (compact.len() == 5 && p.len() > 5 && p.starts_with(compact.as_str()))
    });
    if matched {
        1.45
    } else {
        // Neighboring postal zone in the same city/SCF (same 3-digit prefix on 5-digit ZIP/PLZ,
        // or same 3-char UK/CA outward prefix): gentle tiebreak instead of hard wrong-city penalty
        // so verified in-city rooftops sitting on a ZIP boundary (`5100 Poplar Ave, Memphis 38117`
        // vs `38137`) stay ranked #1 above coarse postal-code fallbacks!
        let same_postal_zone = query_postcodes.iter().any(|p| {
            (compact.len() == 5
                && p.len() == 5
                && compact.bytes().all(|b| b.is_ascii_digit())
                && p.bytes().all(|b| b.is_ascii_digit())
                && compact[..3] == p[..3])
                || (compact.len() >= 5
                    && p.len() >= 5
                    && compact.bytes().any(|b| b.is_ascii_alphabetic())
                    && compact[..3] == p[..3])
        });
        if same_postal_zone {
            -0.35
        } else {
            -1.50
        }
    }
}

/// Intra-shard grounded-locality guard run BEFORE `limit` truncation so single-shard queries and
/// `limit=1` calls never let an ungrounded remote street (`292 High Street South, East Ham`, 20 km
/// from Croydon/Surrey, or `8 Via 24 Maggio, Molinella`, 131 km from Fidenza/43036) beat the true
/// city/postcode inside the same shard.
fn apply_intra_shard_grounding_guard(results: &mut [SearchResult]) {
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

/// Returns `true` when `all_ents` contains at least one matched compact `Layer::Locality` polygon
/// (`popularity < 0.72`) and `(lat, lon)` lies more than ~650 m outside every matched compact
/// locality polygon (e.g. a street in a neighboring village sharing a rural multi-commune postal code).
pub(crate) fn is_outside_matched_locality_polygon(
    all_ents: &[&EntityRecord],
    lat: f64,
    lon: f64,
) -> bool {
    let mut has_compact_poly = false;
    let dlat = 0.006;
    let dlon = 0.006 / lat.to_radians().cos().abs().max(0.2);
    let probes = [
        Point::new(lon, lat),
        Point::new(lon + dlon, lat),
        Point::new(lon - dlon, lat),
        Point::new(lon, lat + dlat),
        Point::new(lon, lat - dlat),
    ];
    for ent in all_ents {
        if ent.layer != Layer::Locality || ent.popularity >= 0.72 {
            continue;
        }
        let Some(geom) = ent.geometry.as_ref() else {
            continue;
        };
        let is_poly = matches!(geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_));
        if !is_poly {
            continue;
        }
        has_compact_poly = true;
        let inside = match geom {
            Geometry::Polygon(p) => probes.iter().any(|pt| p.contains(pt)),
            Geometry::MultiPolygon(mp) => probes.iter().any(|pt| mp.contains(pt)),
            _ => false,
        };
        if inside {
            return false;
        }
    }
    has_compact_poly
}

/// Returns `true` strictly for fine unit-level postcode patterns (~50-200 m precision):
/// UK full unit postcodes (`S1 2JL`, `GL54 3EZ`, `CB24 5NQ`, `AB11 6DB`, `SW1A 1AA`),
/// Canadian 6-char postcodes (`T6B2K4`, `L9S 3T2`, `V6H 3J9`), and Dutch 6-char postcodes
/// (`2012ST`, `1012 JS`). Never matches arbitrary street/place names!
pub(crate) fn is_fine_unit_postcode(attr_norm: &str) -> bool {
    let compact: String = attr_norm.chars().filter(|c| !c.is_whitespace()).collect();
    let b = compact.as_bytes();
    let n = b.len();
    if !(5..=7).contains(&n) || !b.iter().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    // UK full unit postcode: outward (`A9`, `A99`, `A9A`, `AA9`, `AA99`, `AA9A`) + inward (`9AA`).
    let uk_outward_ok = b[0].is_ascii_alphabetic()
        && (b[1].is_ascii_digit() || (b[1].is_ascii_alphabetic() && b[2].is_ascii_digit()));
    let is_uk_full = uk_outward_ok
        && b[n - 3].is_ascii_digit()
        && b[n - 2].is_ascii_alphabetic()
        && b[n - 1].is_ascii_alphabetic();
    let is_ca_full = n == 6
        && b[0].is_ascii_alphabetic()
        && b[1].is_ascii_digit()
        && b[2].is_ascii_alphabetic()
        && b[3].is_ascii_digit()
        && b[4].is_ascii_alphabetic()
        && b[5].is_ascii_digit();
    let is_nl_full = n == 6
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4].is_ascii_alphabetic()
        && b[5].is_ascii_alphabetic();
    is_uk_full || is_ca_full || is_nl_full
}

/// Snap a bare `Layer::Street` fallback (no resolved house number) to a matched `Layer::PostalCode`:
/// - For fine unit postcodes (UK/CA/NL ~50-100 m): project onto the street polyline when within
///   150 m, otherwise snap to the unit postcode centroid (within 5 km).
/// - For standard 4/5-digit postcodes (US/DE/FR/IT/ES/AU): project the postcode centroid onto the
///   matched street polyline whenever the street passes within 2.5 km of the postcode centroid,
///   avoiding 3-6 km errors on long multi-ZIP urban arterials (`Market St 19103`, `6th Ave 10014`,
///   `Woodward Ave 48201`).
fn snap_street_to_micro_postcode(
    primary: &EntityRecord,
    amr_indices: &[usize],
    entities_per_amr: &[Vec<EntityRecord>],
    amrs: &[Amr],
    all_ents: &[&EntityRecord],
) -> Option<(f64, f64)> {
    let primary_norm = normalize_attribute(&primary.name);
    let street_segs: Vec<&EntityRecord> = all_ents
        .iter()
        .copied()
        .filter(|e| e.layer == Layer::Street && normalize_attribute(&e.name) == primary_norm)
        .collect();

    let mut best_fine_snap: Option<(f64, f64, f64)> = None;
    let mut best_std_proj: Option<(f64, f64, f64)> = None;
    for (&amr_idx, group) in amr_indices.iter().zip(entities_per_amr.iter()) {
        let attr = &amrs[amr_idx].attr;
        let area_sr = attr.footprint.area_steradians();
        let is_fine = is_fine_unit_postcode(&attr.norm) || (area_sr > 0.0 && area_sr < 4.0e-9);
        for pc in group.iter().filter(|e| e.layer == Layer::PostalCode) {
            let mut min_seg_dist = haversine_meters(primary.lat, primary.lon, pc.lat, pc.lon);
            let mut best_proj: Option<(f64, f64, f64)> = None;
            for seg in &street_segs {
                let d_cent = haversine_meters(seg.lat, seg.lon, pc.lat, pc.lon);
                if d_cent < min_seg_dist {
                    min_seg_dist = d_cent;
                }
                for ls in extract_linestrings(seg.geometry.as_ref()) {
                    if let Some((pla, plo, pd)) = closest_point_on_linestring(ls, pc.lat, pc.lon) {
                        if pd < min_seg_dist {
                            min_seg_dist = pd;
                        }
                        if best_proj.as_ref().is_none_or(|b| pd < b.2) {
                            best_proj = Some((pla, plo, pd));
                        }
                    }
                }
            }
            if is_fine {
                if let Some((pla, plo, pd)) = best_proj {
                    if pd <= 150.0 {
                        if best_fine_snap.as_ref().is_none_or(|b| pd < b.2) {
                            best_fine_snap = Some((pla, plo, pd));
                        }
                        continue;
                    }
                }
                if min_seg_dist <= 5_000.0
                    && best_fine_snap.as_ref().is_none_or(|b| min_seg_dist < b.2)
                {
                    best_fine_snap = Some((pc.lat, pc.lon, min_seg_dist));
                }
            } else if let Some((pla, plo, pd)) = best_proj {
                // Only project standard 4/5-digit postcode centroids onto long arterials where
                // the road midpoint sits > 900 m from the postcode section (leaves short downtown
                // streets like Melbourne's `Little Lonsdale Street` centered cleanly on themselves!).
                if pd <= 2_500.0
                    && haversine_meters(primary.lat, primary.lon, pla, plo) > 900.0
                    && best_std_proj.as_ref().is_none_or(|b| pd < b.2)
                {
                    best_std_proj = Some((pla, plo, pd));
                }
            }
        }
    }
    best_fine_snap
        .or(best_std_proj)
        .map(|(la, lo, _)| (la, lo))
}

fn closest_point_on_linestring(ls: &LineString<f64>, lat: f64, lon: f64) -> Option<(f64, f64, f64)> {
    let cos_lat = lat.to_radians().cos().abs().max(0.1);
    let mut best: Option<(f64, f64, f64)> = None;
    for seg in ls.0.windows(2) {
        let (a, b) = (seg[0], seg[1]);
        let ax = (a.x - lon) * cos_lat;
        let ay = a.y - lat;
        let bx = (b.x - lon) * cos_lat;
        let by = b.y - lat;
        let dx = bx - ax;
        let dy = by - ay;
        let len2 = dx * dx + dy * dy;
        let t = if len2 > 1e-18 {
            (-(ax * dx + ay * dy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let proj_lon = a.x + t * (b.x - a.x);
        let proj_lat = a.y + t * (b.y - a.y);
        let d = haversine_meters(lat, lon, proj_lat, proj_lon);
        if best.as_ref().is_none_or(|prev| d < prev.2) {
            best = Some((proj_lat, proj_lon, d));
        }
    }
    best
}
