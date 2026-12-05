//! Cross-shard result merging, geographic grounding guard, and deduplication.

use std::collections::HashMap;

use texspace_ingest::{Layer, Source};
use texspace_spatial::haversine_meters;
use texspace_text::normalize_attribute;

use crate::SearchResult;

pub(super) fn merge_and_dedupe_results(mut all_results: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    // Cross-shard geographic-grounding & spatial-join guard:
    // 1. If any routed shard explained a query with >= 2 geographic attributes (e.g. `gb_lon` matching
    //    `["baker st", "london"]`) covering a non-numeric geographic token (`"london"`), penalize
    //    ungrounded single-attribute street interpolations from other shards that dropped it.
    // 2. If any routed shard resolved a true multi-attribute spatial join (`matched_attributes.len() >= 2`,
    //    e.g. `in_north` matching `["taj mahal", "agra"]`) covering the exact same token count, penalize
    //    a noisy single-attribute Overture commercial POI from another shard (e.g. a restaurant in
    //    South India literally named `"Taj Mahal, Agra."`) so genuine spatial joins always win!
    let mut grounded_word_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_admin_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_local_admin_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_postal_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut max_spatial_join_tokens: usize = 0;
    for r in &all_results {
        if r.matched_attributes.len() >= 2 {
            max_spatial_join_tokens = max_spatial_join_tokens.max(r.matched_tokens.len());
            for t in &r.matched_tokens {
                if t.chars().count() >= 3 && !t.bytes().any(|b| b.is_ascii_digit()) {
                    grounded_word_tokens
                        .entry(t.clone())
                        .or_default()
                        .push((r.lat, r.lon));
                }
            }
            // Also ground exact local admin & postal attributes discovered inside multi-attribute
            // spatial joins on fine layers (e.g. `gb_sct` matching `["cavendish way", "glenrothes", "gb"]`
            // as `Layer::Street`, or `it_it` matching `["via xxiv maggio", "fidenza", "43036"]`),
            // so remote shards dropping `"glenrothes"` / `"gosport"` / `"43036"` get penalized!
            if r.confidence >= 0.25
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::Venue
                        | texspace_ingest::Layer::Landmark
                        | texspace_ingest::Layer::Campus
                )
            {
                let primary_norm = normalize_attribute(&r.name);
                for attr in &r.matched_attributes {
                    if is_broad_country_or_code_attr(attr)
                        || *attr == primary_norm
                        || crate::resolve::attr_has_street_suffix(attr)
                    {
                        continue;
                    }
                    let compact_attr: String =
                        attr.chars().filter(|c| !c.is_whitespace()).collect();
                    let attr_is_postal =
                        texspace_text::is_international_postal_token(&compact_attr);
                    for tok in attr.split_whitespace() {
                        let is_postal_tok = ((4..=5).contains(&tok.len())
                            && tok.bytes().all(|b| b.is_ascii_digit()))
                            || texspace_text::is_international_postal_token(tok)
                            || (attr_is_postal && tok.bytes().any(|b| b.is_ascii_digit()));
                        let is_place_tok = tok.chars().count() >= 4
                            && !tok.bytes().any(|b| b.is_ascii_digit())
                            && !is_broad_country_token(tok);
                        if is_postal_tok || is_place_tok {
                            grounded_admin_tokens
                                .entry(tok.to_string())
                                .or_default()
                                .push((r.lat, r.lon));
                            grounded_local_admin_tokens
                                .entry(tok.to_string())
                                .or_default()
                                .push((r.lat, r.lon));
                            if is_postal_tok {
                                grounded_postal_tokens
                                    .entry(tok.to_string())
                                    .or_default()
                                    .push((r.lat, r.lon));
                            }
                        }
                    }
                }
            }
        }
        if matches!(
            r.layer,
            texspace_ingest::Layer::Locality
                | texspace_ingest::Layer::Macrohood
                | texspace_ingest::Layer::PostalCode
                | texspace_ingest::Layer::Region
                | texspace_ingest::Layer::Country
        ) && r.confidence >= 0.25
        {
            let is_local_admin = matches!(
                r.layer,
                texspace_ingest::Layer::Locality
                    | texspace_ingest::Layer::Macrohood
                    | texspace_ingest::Layer::PostalCode
            );
            let is_postal_layer = r.layer == texspace_ingest::Layer::PostalCode;
            for t in &r.matched_tokens {
                // Only ground tokens that matched an exact attribute token (never fuzzy village
                // typos like `"Longdon"` fuzzy-matching `"london"`!).
                let is_exact_attr_tok = r
                    .matched_attributes
                    .iter()
                    .any(|a| a.split_whitespace().any(|w| w == t));
                if !is_exact_attr_tok {
                    continue;
                }
                let is_postal_tok = (t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit()))
                    || texspace_text::is_international_postal_token(t)
                    || (is_postal_layer && t.bytes().any(|b| b.is_ascii_digit()));
                if (t.chars().count() >= 4 && !t.bytes().any(|b| b.is_ascii_digit()))
                    || is_postal_tok
                {
                    grounded_admin_tokens
                        .entry(t.clone())
                        .or_default()
                        .push((r.lat, r.lon));
                    if is_local_admin && !is_broad_country_token(t) {
                        grounded_local_admin_tokens
                            .entry(t.clone())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                    if is_postal_tok {
                        grounded_postal_tokens
                            .entry(t.clone())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                }
            }
        }
    }
    let is_spatially_far_drop =
        |r_lat: f64, r_lon: f64, tok: &str, map: &HashMap<String, Vec<(f64, f64)>>| -> bool {
            match map.get(tok) {
                None => false,
                Some(coords) => coords
                    .iter()
                    .all(|&(la, lo)| haversine_meters(r_lat, r_lon, la, lo) > 35_000.0),
            }
        };
    if !grounded_word_tokens.is_empty()
        || !grounded_admin_tokens.is_empty()
        || !grounded_local_admin_tokens.is_empty()
    {
        for r in &mut all_results {
            // Count UNIQUE matched attributes narrower than a bare country name or 2-letter code
            // (prevents duplicate repeated query tokens like `"LISBOA Lisboa"` -> `["lisbon", "lisbon"]`
            // or `"Москва ... Москва"` -> `["moskva", "moskva"]` from double-counting as 2 distinct attrs!).
            let unique_specific_attrs: std::collections::HashSet<&str> = r
                .matched_attributes
                .iter()
                .map(String::as_str)
                .filter(|a| !is_broad_country_or_code_attr(a))
                .collect();
            let specific_attr_cnt = unique_specific_attrs.len();
            // Detect single-attribute fuzzy hijacking of an exact grounded city/locality on another
            // continent (e.g. `"LISBOA Lisboa pt"` fuzzy-matching street `"7 Lisbon"` in the Philippines
            // 12,156 km away from exact `Locality("Lisboa")`).
            if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Venue
                )
            {
                let fuzzy_hijacked_local = r.matched_tokens.iter().any(|t| {
                    let matched_exact = r
                        .matched_attributes
                        .iter()
                        .any(|a| a.split_whitespace().any(|w| w == t));
                    !matched_exact
                        && is_spatially_far_drop(r.lat, r.lon, t, &grounded_local_admin_tokens)
                });
                if fuzzy_hijacked_local {
                    r.score -= 4.5;
                }
            }
            if r.matched_attributes.len() <= 1 && r.match_type == "interpolated" {
                let dropped_grounded = r.unmatched_tokens.iter().any(|u| {
                    is_spatially_far_drop(r.lat, r.lon, u, &grounded_word_tokens)
                        || is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens)
                });
                if dropped_grounded {
                    r.score -= 3.2;
                }
            } else if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::PostalCode
                )
            {
                let dropped_admin_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens)
                            || is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                if dropped_admin_cnt > 0 {
                    // Penalize an ungrounded Address/Parcel/PostalCode (> 35 km from any grounded
                    // match for the dropped city/postcode/country) so rural addresses 10 km outside
                    // an unincorporated town stay untouched while remote wrong-region hits lose.
                    r.score -= (2.8 + 1.4 * (dropped_admin_cnt as f64)).min(6.0);
                }
            } else if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Venue
                        | texspace_ingest::Layer::Landmark
                        | texspace_ingest::Layer::Campus
                        | texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Locality
                        | texspace_ingest::Layer::Macrohood
                        | texspace_ingest::Layer::Region
                )
            {
                let dropped_local_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                let dropped_admin = r
                    .unmatched_tokens
                    .iter()
                    .any(|u| is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens));
                if dropped_local_cnt > 0 {
                    // Penalize a remote POI/Street/Locality (> 35 km from the grounded city/borough/postcode,
                    // e.g. `"Saint Pauls"` NC vs `"Sheffield S1 2JL"` UK, or `"Port Elizabeth"` St Vincent
                    // vs `"6045 South Africa"`, or `"Aquila"` vs `"Oristano 09170"`).
                    r.score -= (3.6 + 1.4 * (dropped_local_cnt as f64)).min(6.5);
                } else if dropped_admin {
                    r.score -= 2.4;
                } else if r.source == texspace_ingest::Source::Overture
                    && max_spatial_join_tokens >= r.matched_tokens.len()
                    && max_spatial_join_tokens >= 2
                {
                    r.score -= 1.2;
                }
            } else if matches!(
                r.layer,
                texspace_ingest::Layer::Address
                    | texspace_ingest::Layer::Parcel
                    | texspace_ingest::Layer::Street
                    | texspace_ingest::Layer::Venue
                    | texspace_ingest::Layer::Landmark
                    | texspace_ingest::Layer::Campus
            ) {
                // Multi-attribute remote hit that matched a broad Region + Street (e.g.
                // `["via 24 maggio", "emilia romagna"]` in Molinella 131 km away) while dropping
                // >= 2 spatially-far local admin tokens (city + postcode) or dropping a spatially-far
                // postal code without matching any postal code itself.
                let dropped_local_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                let dropped_far_postal = r
                    .unmatched_tokens
                    .iter()
                    .any(|u| is_spatially_far_drop(r.lat, r.lon, u, &grounded_postal_tokens));
                let r_has_postal_attr = r.matched_attributes.iter().any(|a| {
                    let compact: String = a.chars().filter(|c| !c.is_whitespace()).collect();
                    texspace_text::is_international_postal_token(&compact)
                        || (compact.len() == 4 && compact.bytes().all(|b| b.is_ascii_digit()))
                });
                if dropped_local_cnt >= 2 || (dropped_far_postal && !r_has_postal_attr) {
                    r.score -= (3.2 + 0.8 * (dropped_local_cnt as f64)).min(5.5);
                }
            }
        }
    }

    all_results.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.entity_id.cmp(&b.entity_id))
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(limit);
    let mut deduped_norms: Vec<String> = Vec::with_capacity(limit);
    for cand in all_results {
        let cand_norm = normalize_attribute(&cand.name);
        let cand_is_addr = matches!(cand.layer, Layer::Parcel | Layer::Address);
        let cand_is_poi = matches!(cand.layer, Layer::Landmark | Layer::Venue | Layer::Campus);

        let mut merged_into_existing = false;
        for (existing, ex_norm) in deduped.iter_mut().zip(deduped_norms.iter()) {
            let same_source_id = existing.source_id == cand.source_id;
            let ex_is_addr = matches!(existing.layer, Layer::Parcel | Layer::Address);
            let ex_is_poi = matches!(existing.layer, Layer::Landmark | Layer::Venue | Layer::Campus);
            let same_name = !cand_norm.is_empty() && *ex_norm == cand_norm;
            let dist_m = haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon);

            let same_addr = same_name && cand_is_addr && ex_is_addr && dist_m < 250.0;
            let same_ent = same_name
                && ((existing.layer == cand.layer) || (cand_is_poi && ex_is_poi))
                && dist_m < 150.0;

            if same_source_id || same_addr || same_ent {
                // Multi-source conflation: promote an address hit to Tier-1 official cadastral
                // parcel polygon/centroid/APN when a Parcel shard resolves the same address within 250m.
                if same_addr && existing.layer == Layer::Address && cand.layer == Layer::Parcel {
                    existing.entity_id = cand.entity_id;
                    existing.source = cand.source;
                    existing.layer = Layer::Parcel;
                    existing.source_id = cand.source_id.clone();
                    existing.lat = cand.lat;
                    existing.lon = cand.lon;
                    existing.match_type = cand.match_type.clone();
                    existing.match_level = cand.match_level.clone();
                    existing.apn = cand.apn.clone();
                    existing.parcel_geometry = cand.parcel_geometry.clone();
                    existing.score = existing.score.max(cand.score);
                    existing.confidence = existing.confidence.max(cand.confidence);
                } else if same_ent
                    && existing.source == Source::Overture
                    && matches!(cand.source, Source::Osm | Source::Geonames)
                    && cand.score + 0.35 >= existing.score
                {
                    existing.entity_id = cand.entity_id;
                    existing.source = cand.source;
                    existing.source_id = cand.source_id.clone();
                    existing.lat = cand.lat;
                    existing.lon = cand.lon;
                    existing.score = existing.score.max(cand.score);
                    existing.confidence = existing.confidence.max(cand.confidence);
                }
                merged_into_existing = true;
                break;
            }
        }
        if !merged_into_existing {
            deduped.push(cand);
            deduped_norms.push(cand_norm);
            // Allow scanning slightly past `limit` so a slightly lower-scored Parcel shard can
            // still conflate into an existing top-`limit` Address hit before final truncation.
            if deduped.len() >= limit.saturating_mul(2).max(10) {
                break;
            }
        }
    }
    deduped.truncate(limit);
    deduped
}

pub(super) fn is_broad_country_token(tok: &str) -> bool {
    matches!(
        tok,
        "france"
            | "germany"
            | "deutschland"
            | "spain"
            | "espana"
            | "italy"
            | "italia"
            | "netherlands"
            | "nederland"
            | "canada"
            | "australia"
            | "brazil"
            | "brasil"
            | "mexico"
            | "japan"
            | "china"
            | "taiwan"
            | "india"
            | "poland"
            | "polska"
            | "switzerland"
            | "austria"
            | "belgium"
            | "sweden"
            | "norway"
            | "denmark"
            | "finland"
            | "portugal"
            | "ireland"
            | "england"
            | "scotland"
            | "wales"
            | "united"
            | "states"
            | "kingdom"
            | "america"
    )
}

pub(super) fn is_broad_country_or_code_attr(attr: &str) -> bool {
    (attr.len() == 2 && attr.bytes().all(|b| b.is_ascii_alphabetic()))
        || matches!(
            attr,
            "usa" | "united states" | "united kingdom" | "great britain" | "new zealand"
        )
        || is_broad_country_token(attr)
}

pub(super) fn merge_and_dedupe_autocomplete(
    mut all: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    all.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|existing: &SearchResult| {
            existing.source_id == cand.source_id
                || (existing.label.eq_ignore_ascii_case(&cand.label)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 200.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}
