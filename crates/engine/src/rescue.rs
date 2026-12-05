use std::collections::HashMap;

use anyhow::Result;
use geo::Geometry;
use texspace_index::{
    EntityRecord, HouseMatchKind, HouseNumberResolution, IndexReader, LocalEntityLite,
};
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, haversine_meters, Footprint};
use texspace_text::{
    fuzzy_canonicalize_suffix_subseq, has_non_latin_script, is_numeric_like, is_stopword,
    normalize_attribute, phonetic_match, phrase_phonetic_match, romanize_to_latin_variants,
    score_fuzzy_similarity, strip_directional_affix, strip_street_suffix,
};

use crate::ranker::score_and_calibrate;
use crate::resolve::{
    append_context_label, append_context_label_with_postcode, attr_has_street_suffix,
    avg_text_score, build_rank_features, classify_match_level, compute_score,
    compute_token_diagnostics, directional_concordance_adjust, effective_housenumber_for_street,
    extract_street_directional, house_kind_priority, is_container_layer, is_directional,
    is_house_number_adjacent, is_housenumber_modifier, is_outside_matched_locality_polygon,
    is_single_unit_letter, is_unit_designator, postcode_concordance_adjust,
    profile_score_adjustment, try_hyphenated_zone_prefix, SearchResult,
};
use crate::search::{Amr, Interpretation};
use crate::RankingProfile;

/// Paper-aligned Focus-Scoped Lazy AMR Expansion (Sengar et al., ACMGIS '07, Section 5.5):
/// Evaluates relaxed local entity candidates ONLY inside a compact focus (< ~1000 km²)
/// without bloating global exact/trigram indexes:
///   - Path A: Local Streets (fuzzy typos, suffix-omitted bases, split unit letters, pooled sibling
///     segments, directional concordance) when an unmapped house number is present.
///   - Path B: Local POIs/Campuses/Landmarks/Venues when only admin containers matched and
///     uncovered descriptive place tokens remain.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_focus_scoped_lazy_amr_rescue(
    reader: &IndexReader,
    tokens: &[String],
    interp: &Interpretation,
    amrs: &[Amr],
    entities_per_amr: &[Vec<EntityRecord>],
    all_ents: &[&EntityRecord],
    unmapped_house_nums: &[(usize, String)],
    query_postcodes: &[String],
    focus_center: Option<(f64, f64)>,
    focus_point: Option<(f64, f64)>,
    profile: RankingProfile,
    exact_amr_token_mask: u64,
    meaningful_token_count: f64,
    dropped_zip_penalty: f64,
    include_features: bool,
    matched_attrs: &[String],
    unit_mask: u64,
) -> Result<Option<SearchResult>> {
    let Some((fla, flo)) = focus_center else {
        return Ok(None);
    };

    // Scale search bbox smoothly to the focus radius (~6.5 km for a compact ZIP up to ~17 km for a large city).
    let radius_deg = ((interp.focus.area_steradians() / std::f64::consts::PI)
        .sqrt()
        .to_degrees()
        * 1.45)
        .clamp(0.06, 0.16);
    let dlat = radius_deg;
    let dlon = radius_deg / fla.to_radians().cos().abs().max(0.2);

    if !unmapped_house_nums.is_empty() {
        return try_focus_scoped_street_rescue(
            reader,
            tokens,
            interp,
            amrs,
            entities_per_amr,
            all_ents,
            unmapped_house_nums,
            query_postcodes,
            (fla, flo),
            dlat,
            dlon,
            focus_point,
            profile,
            exact_amr_token_mask,
            meaningful_token_count,
            dropped_zip_penalty,
            include_features,
            matched_attrs,
            unit_mask,
        );
    }

    // Helper: detect Overture city+state placeholder Landmarks (e.g. `"Fresno, Calif."` matching
    // `"fresno ca"`) so they act as compact city containers rather than blocking local POI rescue.
    let is_city_state_placeholder = |amr_idx: usize, group: &[EntityRecord]| -> bool {
        let norm = &amrs[amr_idx].attr.norm;
        amrs[amr_idx].exact
            && amrs[amr_idx].subseq.len >= 2
            && group
                .iter()
                .all(|e| e.source == Source::Overture && e.layer == Layer::Landmark)
            && norm
                .split_whitespace()
                .last()
                .is_some_and(|t| {
                    t.len() == 2
                        && t.bytes().all(|b| b.is_ascii_alphabetic())
                        && !texspace_text::is_bare_street_affix(t)
                })
    };

    // Path B: Upgrade interpretations that have a compact container (Locality / PostalCode /
    // Macrohood / city-state placeholder) and NO exact matched non-container entity (Street /
    // Campus / Landmark / Venue / Neighbourhood) when uncovered or only-fuzzy descriptive place
    // tokens remain.
    let has_exact_non_container = interp
        .amr_indices
        .iter()
        .zip(entities_per_amr.iter())
        .any(|(&amr_idx, group)| {
            amrs[amr_idx].exact
                && !is_city_state_placeholder(amr_idx, group)
                && !group.iter().any(|e| is_container_layer(e.layer))
                && group.iter().any(|e| {
                    matches!(
                        e.layer,
                        Layer::Street
                            | Layer::Campus
                            | Layer::Landmark
                            | Layer::Venue
                            | Layer::Neighbourhood
                            | Layer::Microhood
                    )
                })
        });
    let compact_container = all_ents
        .iter()
        .copied()
        .find(|e| matches!(e.layer, Layer::Locality | Layer::PostalCode | Layer::Macrohood))
        .or_else(|| {
            interp
                .amr_indices
                .iter()
                .zip(entities_per_amr.iter())
                .find_map(|(&amr_idx, group)| {
                    if is_city_state_placeholder(amr_idx, group) {
                        group.first()
                    } else {
                        None
                    }
                })
        });
    if let Some(container_ent) = compact_container {
        if !has_exact_non_container {
            // If a fuzzy non-container AMR (e.g. fuzzy street `"s dewolf"`), a point city-state
            // placeholder (`"Fresno, Calif."`), or a major metropolis container (`popularity >= 0.75`,
            // e.g. São Paulo / Madrid / Paris / Chicago) produced a narrow focus, search across the
            // full metro radius so outer-borough civic POIs are never missed.
            let has_fuzzy_narrower = interp.amr_indices.iter().any(|&i| !amrs[i].exact);
            let is_point_city_placeholder = !is_container_layer(container_ent.layer);
            let is_major_metro =
                container_ent.layer == Layer::Locality && container_ent.popularity >= 0.75;
            let (poi_center, poi_dlat, poi_dlon, enforce_focus_s2) =
                if has_fuzzy_narrower || is_point_city_placeholder || is_major_metro {
                    let r = if is_major_metro { 0.22f64 } else { 0.14f64 };
                    (
                        (container_ent.lat, container_ent.lon),
                        r,
                        r / container_ent.lat.to_radians().cos().abs().max(0.2),
                        false,
                    )
                } else {
                    ((fla, flo), dlat, dlon, true)
                };
            return try_focus_scoped_poi_rescue(
                reader,
                tokens,
                interp,
                amrs,
                entities_per_amr,
                all_ents,
                poi_center,
                poi_dlat,
                poi_dlon,
                enforce_focus_s2,
                focus_point,
                profile,
                exact_amr_token_mask,
                meaningful_token_count,
                dropped_zip_penalty,
                include_features,
                matched_attrs,
                unit_mask,
            );
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
fn try_focus_scoped_street_rescue(
    reader: &IndexReader,
    tokens: &[String],
    interp: &Interpretation,
    amrs: &[Amr],
    entities_per_amr: &[Vec<EntityRecord>],
    all_ents: &[&EntityRecord],
    unmapped_house_nums: &[(usize, String)],
    query_postcodes: &[String],
    focus_center: (f64, f64),
    dlat: f64,
    dlon: f64,
    focus_point: Option<(f64, f64)>,
    profile: RankingProfile,
    exact_amr_token_mask: u64,
    meaningful_token_count: f64,
    dropped_zip_penalty: f64,
    include_features: bool,
    matched_attrs: &[String],
    unit_mask: u64,
) -> Result<Option<SearchResult>> {
    let (fla, flo) = focus_center;

    // Extract candidate street text spans adjacent to each unmapped house number.
    // Tuple: (effective_hn, normalized_span, token_bitmask)
    let mut cand_spans: Vec<(String, String, u64)> = Vec::new();
    for (tok_idx, hn) in unmapped_house_nums {
        let hn_bit = if *tok_idx < 64 { 1u64 << *tok_idx } else { 0 };
        // Optional split unit letter (`"12 B Oak"`) or European modifier (`"20 bis Ave ..."`).
        // Only glue a single unit letter when `hn` is purely numeric AND an uncovered alphabetic
        // street token immediately follows (never glue Russian `"г."` (`"g"`) onto `"15k1"` or
        // before a covered city like `"г. Москва"`!).
        let hn_pure_digits = !hn.is_empty() && hn.bytes().all(|b| b.is_ascii_digit());
        let (effective_hn, start_j, unit_bit) = match tokens.get(tok_idx + 1) {
            Some(mid)
                if hn_pure_digits
                    && (tok_idx + 1) < 64
                    && ((interp.covered_mask | unit_mask) & (1u64 << (tok_idx + 1))) == 0
                    && is_single_unit_letter(mid.as_str())
                    && tokens.get(tok_idx + 2).is_some_and(|next| {
                        (tok_idx + 2) < 64
                            && ((interp.covered_mask | unit_mask) & (1u64 << (tok_idx + 2))) == 0
                            && next.chars().any(|c| c.is_alphabetic())
                    }) =>
            {
                (format!("{hn}{mid}"), tok_idx + 2, 1u64 << (tok_idx + 1))
            }
            Some(mid)
                if (tok_idx + 1) < 64
                    && ((interp.covered_mask | unit_mask) & (1u64 << (tok_idx + 1))) == 0
                    && is_housenumber_modifier(mid.as_str()) =>
            {
                (hn.clone(), tok_idx + 2, 1u64 << (tok_idx + 1))
            }
            _ => (hn.clone(), tok_idx + 1, 0u64),
        };

        // Forward span after house number (handles typos, frontage qualifiers, UK `"The ..."`
        // streets, and extended EU names)
        let mut fwd: Vec<&str> = Vec::new();
        let mut fwd_mask = hn_bit | unit_bit;
        let (eff_hn_for_span, prefix_mask_bit) = match try_hyphenated_zone_prefix(
            tokens,
            *tok_idx,
            &effective_hn,
            interp.covered_mask,
        ) {
            Some((joined, pidx)) if pidx < 64 => (Some(joined), 1u64 << pidx),
            _ => (None, 0u64),
        };
        let mut j = start_j;
        while j < tokens.len() && j < 64 && fwd.len() < 6 {
            let blocked_stopword =
                is_stopword(&tokens[j]) && !(fwd.is_empty() && tokens[j] == "the");
            if ((interp.covered_mask | unit_mask) & (1u64 << j)) != 0
                || is_unit_designator(&tokens[j])
                || blocked_stopword
                || (is_numeric_like(&tokens[j]) && tokens[j].len() >= 4)
            {
                break;
            }
            fwd.push(&tokens[j]);
            fwd_mask |= 1u64 << j;
            j += 1;
        }
        if !fwd.is_empty() {
            let raw = fwd.join(" ");
            let fixed = fuzzy_canonicalize_suffix_subseq(&raw).unwrap_or(raw);
            if fixed.len() >= 4 && fixed.chars().any(|c| c.is_ascii_alphabetic()) {
                if let Some(joined) = eff_hn_for_span {
                    cand_spans.push((joined, fixed.clone(), fwd_mask | prefix_mask_bit));
                }
                cand_spans.push((effective_hn.clone(), fixed, fwd_mask));
            }
        }
        // Backward span before house number (`"Manro Dr 46"`, `"Via 24 Maggio 8"`,
        // `"Via Tibaldi Gaetano 10 Scala B"`). Always try when `*tok_idx > 0` so trailing
        // uncovered qualifiers (e.g. `"Scala B"`, `"Hinterhaus"`) cannot block European streets.
        if *tok_idx > 0 {
            let mut bwd: Vec<&str> = Vec::new();
            let mut bwd_mask = hn_bit;
            let mut k = *tok_idx;
            while k > 0 && bwd.len() < 5 {
                k -= 1;
                if k >= 64
                    || ((interp.covered_mask | unit_mask) & (1u64 << k)) != 0
                    || is_unit_designator(&tokens[k])
                    || is_stopword(&tokens[k])
                    || (is_numeric_like(&tokens[k]) && tokens[k].len() >= 4)
                {
                    break;
                }
                bwd.push(&tokens[k]);
                bwd_mask |= 1u64 << k;
            }
            if !bwd.is_empty() {
                bwd.reverse();
                let raw = bwd.join(" ");
                let fixed = fuzzy_canonicalize_suffix_subseq(&raw).unwrap_or(raw);
                if fixed.len() >= 4 && fixed.chars().any(|c| c.is_ascii_alphabetic()) {
                    // European trailing unit letter (`"Via Delleani Lorenzo, 13/B"` -> try `"13b"` first).
                    if hn_pure_digits {
                        if let Some(mid) = tokens.get(tok_idx + 1) {
                            if (tok_idx + 1) < 64
                                && ((interp.covered_mask | unit_mask) & (1u64 << (tok_idx + 1))) == 0
                                && is_single_unit_letter(mid.as_str())
                            {
                                let joined = format!("{hn}{mid}");
                                if !cand_spans.iter().any(|(h, s, _)| h == &joined && s == &fixed) {
                                    cand_spans.push((
                                        joined,
                                        fixed.clone(),
                                        bwd_mask | (1u64 << (tok_idx + 1)),
                                    ));
                                }
                            }
                        }
                    }
                    if !cand_spans.iter().any(|(h, s, _)| h == hn && s == &fixed) {
                        cand_spans.push((hn.clone(), fixed, bwd_mask));
                    }
                }
            }
        }
        // Also retry adjacent covered Street AMRs whose direct house-number lookup failed
        // (e.g. bare OA stub `"S WILLOW"` in `"2300 South Willow, Fresno, CA 93725"`, or bare
        // highway centerline `"W Ben White Blvd"` whose rooftops live on
        // `"West Ben White Boulevard Service Road Eastbound"`!).
        for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
            let amr = &amrs[amr_idx];
            if group.iter().any(|e| e.layer == Layer::Street)
                && is_house_number_adjacent(tokens, *tok_idx, &amr.subseq)
            {
                let span_text = amr.attr.norm.clone();
                if span_text.len() >= 4 && !cand_spans.iter().any(|(_, s, _)| s == &span_text) {
                    let (eff, _) =
                        effective_housenumber_for_street(tokens, *tok_idx, hn, &amr.subseq);
                    cand_spans.push((eff, span_text, hn_bit | amr.subseq.mask));
                }
            }
        }
    }

    if cand_spans.is_empty() {
        return Ok(None);
    }

    let local_streets = reader.fetch_local_entities_in_bbox(
        &[Layer::Street],
        fla - dlat,
        flo - dlon,
        fla + dlat,
        flo + dlon,
        2_000,
    )?;
    if local_streets.is_empty() {
        return Ok(None);
    }

    // Pool sibling local street segments by normalized name (keeps directional names distinct).
    // When a Latin-script query searches inside a non-Latin city (e.g. Beijing, Moscow, Seoul,
    // Athens), automatically bucket native-script streets under their deterministic Latin
    // romanizations on the fly so queries work even on pre-built shards lacking `name:en`!
    let has_ascii_span = cand_spans.iter().any(|(_, sp, _)| sp.is_ascii());
    let mut street_buckets: HashMap<String, Vec<&LocalEntityLite>> = HashMap::new();
    for s in &local_streets {
        let s_norm = normalize_attribute(&s.name);
        if s_norm.len() >= 4 {
            street_buckets.entry(s_norm).or_default().push(s);
        }
        if has_ascii_span && has_non_latin_script(&s.name) {
            for rom in romanize_to_latin_variants(&s.name) {
                if rom.len() >= 4 {
                    street_buckets.entry(rom).or_default().push(s);
                }
            }
        }
    }

    // First rank candidate street buckets by text similarity + directional concordance, then
    // resolve house numbers on the top matches (keeps SQLite I/O tiny!).
    struct BestStreetRescue {
        entity_id: i64,
        street_name: String,
        popularity: f64,
        hit: HouseNumberResolution,
        sim: f64,
        dir_adj: f64,
        span_mask: u64,
        rank_quality: f64,
    }
    struct BestStreetOnlyRescue {
        entity_id: i64,
        source: Source,
        source_id: String,
        street_name: String,
        lat: f64,
        lon: f64,
        popularity: f64,
        sim: f64,
        dir_adj: f64,
        span_mask: u64,
        rank_quality: f64,
    }
    let mut best: Option<BestStreetRescue> = None;
    let mut best_street_only: Option<BestStreetOnlyRescue> = None;

    for (effective_hn, span_norm, span_mask) in &cand_spans {
        let span_clean = strip_roadway_qualifiers(span_norm);
        let span_has_suffix = attr_has_street_suffix(&span_clean);
        let span_nosuf = strip_street_suffix(&span_clean);
        let span_no_dir = strip_directional_affix(&span_clean);
        let q_dir = extract_street_directional(&span_clean);

        let mut scored_buckets: Vec<(&str, f64, f64, &Vec<&LocalEntityLite>)> = Vec::new();
        for (s_norm, segs) in &street_buckets {
            let s_clean = strip_roadway_qualifiers(s_norm);
            let s_dir = extract_street_directional(&s_clean);
            let dir_adj = directional_concordance_adjust(q_dir, s_dir);
            if dir_adj < -2.5 {
                // Reject explicit opposite-directional street (`W` vs `E`, `N` vs `S`).
                continue;
            }

            let mut sim = score_fuzzy_similarity(span_norm, s_norm);
            if s_clean != *s_norm || span_clean != *span_norm {
                // Divided-roadway / frontage-road sibling recovery (`"w ben white blvd"` ->
                // `"w ben white blvd service rd eastbound"`, `"e united states hwy 290"` ->
                // `"e united states hwy 290 westbound"`).
                if span_clean == s_clean {
                    sim = sim.max(0.96);
                } else {
                    sim = sim.max(score_fuzzy_similarity(&span_clean, &s_clean) * 0.96);
                }
            }
            if let Some(s_nodir) = strip_directional_affix(&s_clean) {
                sim = sim.max(score_fuzzy_similarity(&span_clean, &s_nodir) * 0.98);
                if let Some(q_nodir) = &span_no_dir {
                    sim = sim.max(score_fuzzy_similarity(q_nodir, &s_nodir));
                }
                // Suffix-omitted + directional-omitted (`"dewoody"` vs `"n dewoody st"`)
                if !span_has_suffix {
                    if let Some(s_nodir_nosuf) = strip_street_suffix(&s_nodir) {
                        if span_clean == s_nodir_nosuf {
                            sim = sim.max(0.93);
                        } else if span_clean.len() >= 5 {
                            let fsim = score_fuzzy_similarity(&span_clean, &s_nodir_nosuf);
                            if fsim >= 0.85 {
                                sim = sim.max(fsim * 0.92);
                            }
                        }
                    }
                }
            }
            if let Some(s_nosuf) = strip_street_suffix(&s_clean) {
                if !span_has_suffix {
                    // Suffix-omitted exact or high-similarity match (`"w saginaw"` -> `"w saginaw way"`,
                    // `"s willow"` -> `"s willow ave"`, `"dewoody"` -> `"dewoody st"`).
                    if span_clean == s_nosuf {
                        sim = sim.max(0.96);
                    } else if span_clean.len() >= 5 {
                        let fsim = score_fuzzy_similarity(&span_clean, &s_nosuf);
                        if fsim >= 0.85 {
                            sim = sim.max(fsim * 0.94);
                        }
                    }
                    if q_dir.is_none() {
                        if let Some((first, rest)) = s_nosuf.split_once(' ') {
                            if is_directional(first) && rest.len() >= 4 {
                                if span_clean == rest {
                                    sim = sim.max(0.93);
                                } else if span_clean.len() >= 5 {
                                    let fsim = score_fuzzy_similarity(&span_clean, rest);
                                    if fsim >= 0.86 {
                                        sim = sim.max(fsim * 0.92);
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(q_stem) = &span_nosuf {
                    // Wrong-suffix exact stem recovery inside compact focus (`"n augusta ave"` -> `"n augusta st"`).
                    if q_stem.len() >= 4 && q_stem == &s_nosuf {
                        sim = sim.max(0.92);
                    }
                }
            }

            // European / Romance extended street-name, surname-first swap, Arabic<->Roman date
            // numeral, and abbreviated-initials recovery inside compact focus (e.g.
            // `"via tibaldi gaetano"` <-> `"via gaetano tibaldi"`, `"via 24 maggio"` <->
            // `"via xxiv maggio"`, `"pl de leurope les fougeres"` -> `"pl de leurope jean monnet"`).
            if sim < 0.96 {
                if let Some(ext_sim) = match_extended_prefix_street(&span_clean, &s_clean) {
                    sim = sim.max(ext_sim);
                }
            }

            // Focus-scoped Double Metaphone phonetic rescue (`"filmore st"` -> `"fillmore st"`,
            // `"shwarz ave"` -> `"schwartz ave"`, `"la joya blvd"` -> `"la jolla blvd"`).
            if (0.56..0.78).contains(&sim) {
                let q_core = span_nosuf.as_deref().unwrap_or(span_clean.as_str());
                let s_nosuf_opt = strip_street_suffix(&s_clean);
                let s_core = s_nosuf_opt.as_deref().unwrap_or(s_clean.as_str());
                let q_core_nd = strip_directional_affix(q_core);
                let s_core_nd = strip_directional_affix(s_core);
                let q_stem = q_core_nd.as_deref().unwrap_or(q_core);
                let s_stem = s_core_nd.as_deref().unwrap_or(s_core);
                if q_stem.len() >= 4
                    && s_stem.len() >= 4
                    && phrase_phonetic_match(q_stem, s_stem)
                {
                    sim = sim.max(0.87);
                }
            }

            // Strict threshold keeps fake/gibberish streets completely out (0% hallucination FPR).
            if sim >= 0.78 {
                scored_buckets.push((s_norm.as_str(), sim, dir_adj, segs));
            }
        }

        scored_buckets.sort_unstable_by(|a, b| {
            (b.1 * 4.0 + b.2)
                .total_cmp(&(a.1 * 4.0 + a.2))
                .then_with(|| a.0.cmp(b.0))
        });
        scored_buckets.truncate(12);

        for (_s_norm, sim, dir_adj, segs) in scored_buckets {
            let mut ordered: Vec<&LocalEntityLite> = segs.clone();
            ordered.sort_unstable_by(|a, b| {
                haversine_meters(a.lat, a.lon, fla, flo)
                    .total_cmp(&haversine_meters(b.lat, b.lon, fla, flo))
                    .then_with(|| a.entity_id.cmp(&b.entity_id))
            });
            let seg_ids: Vec<i64> = ordered.iter().map(|s| s.entity_id).collect();
            let full_ents = reader.fetch_entities_by_ids(&seg_ids)?;
            let seg_geoms: Vec<&Geometry<f64>> =
                full_ents.iter().filter_map(|e| e.geometry.as_ref()).collect();

            if let Ok(Some(hit)) = reader.resolve_house_number_pooled_with_postcodes(
                &seg_ids,
                effective_hn,
                &seg_geoms,
                Some(focus_center),
                query_postcodes,
            ) {
                let pc_adj = postcode_concordance_adjust(&hit.postcode, query_postcodes);
                let within_focus = !interp
                    .focus
                    .intersect(&cover_point(hit.lat, hit.lon, 2_500.0, 4))
                    .is_empty()
                    || (pc_adj > 0.0 && haversine_meters(hit.lat, hit.lon, fla, flo) <= 16_000.0);
                if !within_focus {
                    continue;
                }
                let rep = ordered
                    .iter()
                    .copied()
                    .find(|s| s.entity_id == hit.street_entity_id)
                    .unwrap_or(ordered[0]);
                let outside_loc_pen =
                    if is_outside_matched_locality_polygon(all_ents, hit.lat, hit.lon) {
                        -2.0
                    } else {
                        0.0
                    };
                let rank_quality = sim * 4.0
                    + (house_kind_priority(hit.kind) as f64) * 1.4
                    + dir_adj
                    + pc_adj
                    + outside_loc_pen;
                let better = best
                    .as_ref()
                    .is_none_or(|prev| rank_quality > prev.rank_quality + 0.02);
                if better {
                    best = Some(BestStreetRescue {
                        entity_id: rep.entity_id,
                        street_name: rep.name.clone(),
                        popularity: rep.popularity,
                        hit,
                        sim,
                        dir_adj,
                        span_mask: *span_mask,
                        rank_quality,
                    });
                }
            } else if sim >= 0.90
                && dir_adj >= 0.0
                && best.is_none()
                && dropped_zip_penalty == 0.0
                && !all_ents.iter().any(|e| e.layer == Layer::Street)
            {
                // High-confidence rescued street inside compact focus whose OSM/OA segments have
                // zero house numbers (e.g. Italian surname-first `"Via Battisti Cesare"` ->
                // `"Via Cesare Battisti"` in Viareggio, or `"Via 24 Maggio"` -> `"Via XXIV Maggio"`):
                // return the matched in-focus street segment instead of falling back to a 5 km ZIP!
                if let Some(rep) = ordered.first().copied() {
                    let within_focus = !interp
                        .focus
                        .intersect(&cover_point(rep.lat, rep.lon, 2_500.0, 4))
                        .is_empty();
                    if within_focus && !is_outside_matched_locality_polygon(all_ents, rep.lat, rep.lon)
                    {
                        let d_km = haversine_meters(rep.lat, rep.lon, fla, flo) / 1000.0;
                        let q = sim * 4.0 + dir_adj - d_km * 0.05;
                        if best_street_only
                            .as_ref()
                            .is_none_or(|prev| q > prev.rank_quality + 0.02)
                        {
                            if let Some(full) =
                                full_ents.iter().find(|e| e.entity_id == rep.entity_id)
                            {
                                best_street_only = Some(BestStreetOnlyRescue {
                                    entity_id: rep.entity_id,
                                    source: full.source,
                                    source_id: full.source_id.clone(),
                                    street_name: rep.name.clone(),
                                    lat: rep.lat,
                                    lon: rep.lon,
                                    popularity: rep.popularity,
                                    sim,
                                    dir_adj,
                                    span_mask: *span_mask,
                                    rank_quality: q,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    let Some(win) = best else {
        let Some(swin) = best_street_only else {
            return Ok(None);
        };
        // Strip the unresolved house-number bit from coverage count so match diagnostics stay honest.
        let covered_tokens = (interp.covered_mask | swin.span_mask).count_ones().saturating_sub(1) as f64;
        let avg_text = (avg_text_score(&interp.amr_indices, amrs)
            * (interp.amr_indices.len() as f64)
            + swin.sim)
            / ((interp.amr_indices.len() + 1) as f64);
        let cov_ratio = (covered_tokens / meaningful_token_count).min(1.0);
        let heuristic = compute_score(
            cov_ratio,
            avg_text,
            Layer::Street.specificity_weight(),
            swin.popularity.max(0.5),
            interp.focus.area_steradians(),
            0.0,
            0.0,
            focus_point,
            (swin.lat, swin.lon),
        ) + swin.dir_adj
            - dropped_zip_penalty;
        let feats = build_rank_features(
            covered_tokens,
            meaningful_token_count,
            &interp.amr_indices,
            amrs,
            Some(swin.sim),
            Layer::Street.specificity_weight(),
            swin.popularity.max(0.5),
            interp.focus.area_steradians(),
            None,
            false,
            false,
            true,
            swin.dir_adj,
            dropped_zip_penalty > 0.0,
            swin.source == Source::Overture,
            focus_point,
            (swin.lat, swin.lon),
            true,
        );
        let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
        score += profile_score_adjustment(
            profile,
            Layer::Street,
            None,
            false,
            false,
            false,
            swin.popularity.max(0.5),
            swin.dir_adj,
            cov_ratio,
            true,
        );
        let (matched_tokens, unmatched_tokens, conflicting_tokens) = compute_token_diagnostics(
            tokens,
            interp.covered_mask | swin.span_mask,
            exact_amr_token_mask,
            unit_mask,
        );
        let label = append_context_label(reader, &swin.street_name, all_ents)?;
        let mut attrs = matched_attrs.to_vec();
        attrs.push(normalize_attribute(&swin.street_name));
        return Ok(Some(SearchResult {
            entity_id: swin.entity_id,
            source: swin.source,
            layer: Layer::Street,
            source_id: swin.source_id,
            name: swin.street_name,
            label,
            lat: swin.lat,
            lon: swin.lon,
            score,
            confidence,
            match_type: "entity".to_string(),
            match_level: "street".to_string(),
            housenumber: None,
            unit: None,
            apn: None,
            parcel_geometry: None,
            matched_attributes: attrs,
            matched_tokens,
            unmatched_tokens,
            conflicting_tokens,
            rank_features: include_features.then(|| feats.to_array().to_vec()),
            bbox: None,
            polygon: None,
            geometry: None,
            zoom: None,
        }));
    };

    let covered_tokens = (interp.covered_mask | win.span_mask).count_ones() as f64;
    let avg_text =
        (avg_text_score(&interp.amr_indices, amrs) * (interp.amr_indices.len() as f64) + win.sim)
            / ((interp.amr_indices.len() + 1) as f64);
    let (addr_boost, layer, source, source_id) = match win.hit.kind {
        HouseMatchKind::ParcelExact => (
            2.1,
            Layer::Parcel,
            Source::Parcels,
            format!(
                "parcel:{}:{}",
                win.hit.parcel_id.unwrap_or(0),
                win.hit.apn.as_deref().unwrap_or("")
            ),
        ),
        HouseMatchKind::AddressExact => (
            1.7,
            Layer::Address,
            Source::OpenAddresses,
            format!("addr:{}:{}", win.entity_id, win.hit.housenumber),
        ),
        HouseMatchKind::StreetInterpolated => (
            1.05,
            Layer::Address,
            Source::Osm,
            format!("interp:{}:{}", win.entity_id, win.hit.housenumber),
        ),
    };
    let pc_concordance = postcode_concordance_adjust(&win.hit.postcode, query_postcodes);
    let out_of_locality_penalty =
        if is_outside_matched_locality_polygon(all_ents, win.hit.lat, win.hit.lon) {
            2.0
        } else {
            0.0
        };
    let heuristic = compute_score(
        (covered_tokens / meaningful_token_count).min(1.0),
        avg_text,
        layer.specificity_weight(),
        win.popularity.max(0.5),
        interp.focus.area_steradians(),
        addr_boost,
        0.0,
        focus_point,
        (win.hit.lat, win.hit.lon),
    ) + win.dir_adj
        + pc_concordance
        - dropped_zip_penalty
        - out_of_locality_penalty;
    let feats = build_rank_features(
        covered_tokens,
        meaningful_token_count,
        &interp.amr_indices,
        amrs,
        Some(win.sim),
        layer.specificity_weight(),
        win.popularity.max(0.5),
        interp.focus.area_steradians(),
        Some(win.hit.kind),
        win.hit.building_snapped,
        false,
        true,
        win.dir_adj,
        dropped_zip_penalty > 0.0,
        source == Source::Overture,
        focus_point,
        (win.hit.lat, win.hit.lon),
        false,
    );
    let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
    let cov_ratio = (covered_tokens / meaningful_token_count).min(1.0);
    score += profile_score_adjustment(
        profile,
        layer,
        Some(win.hit.kind),
        win.hit.building_snapped,
        false,
        win.hit.apn.is_some(),
        win.popularity.max(0.5),
        win.dir_adj,
        cov_ratio,
        false,
    );
    let (matched_tokens, unmatched_tokens, conflicting_tokens) = compute_token_diagnostics(
        tokens,
        interp.covered_mask | win.span_mask,
        exact_amr_token_mask,
        unit_mask,
    );
    let match_level = classify_match_level(
        layer,
        Some(win.hit.kind),
        win.hit.building_snapped,
        false,
        !unmatched_tokens.is_empty(),
    );
    let name = format!("{} {}", win.hit.housenumber, win.street_name);
    let label = append_context_label_with_postcode(
        reader,
        &name,
        all_ents,
        (!win.hit.postcode.is_empty()).then_some(win.hit.postcode.as_str()),
    )?;
    let parcel_geometry = win
        .hit
        .parcel_geom
        .as_ref()
        .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
    let mut attrs = matched_attrs.to_vec();
    attrs.push(normalize_attribute(&win.street_name));
    Ok(Some(SearchResult {
        entity_id: win.entity_id,
        source,
        layer,
        source_id,
        name,
        label,
        lat: win.hit.lat,
        lon: win.hit.lon,
        score,
        confidence,
        match_type: win.hit.kind.as_str().to_string(),
        match_level,
        housenumber: Some(win.hit.housenumber),
        unit: None,
        apn: win.hit.apn,
        parcel_geometry,
        matched_attributes: attrs,
        matched_tokens,
        unmatched_tokens,
        conflicting_tokens,
        rank_features: include_features.then(|| feats.to_array().to_vec()),
        bbox: None,
        polygon: None,
        geometry: None,
        zoom: None,
    }))
}

/// Strip divided-roadway / frontage-road qualifiers (`service rd`, `frontage rd`, `access rd`,
/// `northbound`/`southbound`/`eastbound`/`westbound`/`nb`/`sb`/`eb`/`wb`/`svrd`) and expand
/// US highway prefixes (`fm`/`rm`/`sh`/`us`) so local street rescue matches frontage rooftops.
fn strip_roadway_qualifiers(norm: &str) -> String {
    let raw: Vec<&str> = norm.split_whitespace().collect();
    let mut toks: Vec<&str> = Vec::with_capacity(raw.len() + 3);
    let mut i = 0;
    while i < raw.len() {
        let t = raw[i];
        if matches!(
            t,
            "northbound" | "southbound" | "eastbound" | "westbound" | "nb" | "sb" | "eb" | "wb" | "svrd"
        ) {
            i += 1;
            continue;
        }
        if matches!(t, "service" | "frontage" | "access") && raw.get(i + 1).copied() == Some("rd") {
            i += 2;
            continue;
        }
        let next_is_num = raw
            .get(i + 1)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if next_is_num {
            match t {
                "fm" => {
                    toks.extend_from_slice(&["farm", "to", "market"]);
                    i += 1;
                    continue;
                }
                "rm" => {
                    toks.extend_from_slice(&["ranch", "to", "market"]);
                    i += 1;
                    continue;
                }
                "sh" => {
                    toks.extend_from_slice(&["state", "hwy"]);
                    i += 1;
                    continue;
                }
                "us" => {
                    toks.extend_from_slice(&["united", "states", "hwy", raw[i + 1]]);
                    if raw.get(i + 2).copied() == Some("hwy") {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    continue;
                }
                _ => {}
            }
        }
        toks.push(t);
        i += 1;
    }
    // Collapse duplicate `hwy hwy` if present (`n united states hwy 183 hwy`).
    if toks.len() >= 3 && toks.last().copied() == Some("hwy") && toks.contains(&"united") {
        toks.pop();
    }
    toks.join(" ")
}

fn arabic_to_roman_day(tok: &str) -> Option<&'static str> {
    match tok {
        "1" => Some("i"),
        "2" => Some("ii"),
        "3" => Some("iii"),
        "4" => Some("iv"),
        "5" => Some("v"),
        "6" => Some("vi"),
        "7" => Some("vii"),
        "8" => Some("viii"),
        "9" => Some("ix"),
        "10" => Some("x"),
        "11" => Some("xi"),
        "12" => Some("xii"),
        "13" => Some("xiii"),
        "14" => Some("xiv"),
        "15" => Some("xv"),
        "16" => Some("xvi"),
        "17" => Some("xvii"),
        "18" => Some("xviii"),
        "19" => Some("xix"),
        "20" => Some("xx"),
        "21" => Some("xxi"),
        "22" => Some("xxii"),
        "23" => Some("xxiii"),
        "24" => Some("xxiv"),
        "25" => Some("xxv"),
        "26" => Some("xxvi"),
        "27" => Some("xxvii"),
        "28" => Some("xxviii"),
        "29" => Some("xxix"),
        "30" => Some("xxx"),
        "31" => Some("xxxi"),
        _ => None,
    }
}

/// Match European/Romance extended street names (`"pl de leurope les fougeres"` ->
/// `"pl de leurope jean monnet"`), Italian surname-first person-name transpositions
/// (`"via tibaldi gaetano"` <-> `"via gaetano tibaldi"`, `"via de gasperi alcide"` <->
/// `"via alcide de gasperi"`), European Arabic<->Roman date-street numerals
/// (`"via 24 maggio"` <-> `"via xxiv maggio"`, `"via 20 settembre"` <-> `"via xx settembre"`),
/// abbreviated personal-name streets (`"impasse ch et l jacquard"` -> `"impasse charles et louis jacquard"`),
/// and omitted given-name / title variants (`"rue gambetta"` <-> `"rue leon gambetta"`) inside a compact focus.
fn match_extended_prefix_street(q_norm: &str, s_norm: &str) -> Option<f64> {
    let q_toks: Vec<&str> = q_norm.split_whitespace().collect();
    let s_toks: Vec<&str> = s_norm.split_whitespace().collect();
    if q_toks.len() < 2 || s_toks.len() < 2 {
        return None;
    }
    let is_prefix_street_type = |t: &str| {
        matches!(
            t,
            "rue"
                | "ave"
                | "blvd"
                | "pl"
                | "impasse"
                | "allee"
                | "chemin"
                | "cours"
                | "quai"
                | "calle"
                | "paseo"
                | "plz"
                | "via"
                | "viale"
                | "corso"
                | "largo"
                | "vicolo"
                | "strada"
                | "piazzale"
                | "contrada"
                | "salita"
                | "lungomare"
                | "passaggio"
                | "carrer"
                | "calzada"
                | "rua"
                | "travessa"
        )
    };
    if !is_prefix_street_type(q_toks[0]) || q_toks[0] != s_toks[0] {
        return None;
    }
    // 0a. Exact token-multiset transposition after shared street prefix
    //     (e.g. Italian `"via tibaldi gaetano"` <-> `"via gaetano tibaldi"`,
    //      `"via de gasperi alcide"` <-> `"via alcide de gasperi"`).
    if q_toks.len() == s_toks.len() && (3..=5).contains(&q_toks.len()) {
        let mut q_rest = q_toks[1..].to_vec();
        let mut s_rest = s_toks[1..].to_vec();
        q_rest.sort_unstable();
        s_rest.sort_unstable();
        if q_rest == s_rest {
            return Some(0.96);
        }
    }
    // 0b. European Arabic <-> Roman numeral 1..=31 match on identical surrounding tokens
    //     (e.g. `"via 24 maggio"` <-> `"via xxiv maggio"`, `"via 4 novembre"` <-> `"via iv novembre"`).
    if q_toks.len() == s_toks.len() && q_toks.len() >= 3 {
        let mut roman_swaps = 0usize;
        let all_match = q_toks[1..].iter().zip(s_toks[1..].iter()).all(|(&a, &b)| {
            if a == b {
                true
            } else if arabic_to_roman_day(a) == Some(b) || arabic_to_roman_day(b) == Some(a) {
                roman_swaps += 1;
                true
            } else {
                false
            }
        });
        if all_match && roman_swaps > 0 {
            return Some(0.96);
        }
    }
    // 1. Shared 3+ token prefix with >= 10 chars AND at least one distinctive non-connector
    //    content token after the generic street type (e.g. `"pl de leurope"` -> `"leurope"`,
    //    never generic `"chemin de la"` or `"rue du general"`!).
    let common_prefix = q_toks
        .iter()
        .zip(s_toks.iter())
        .take_while(|(a, b)| a == b)
        .count();
    if common_prefix >= 3 {
        let is_non_distinctive_prefix_tok = |t: &str| {
            matches!(
                t,
                "de" | "du"
                    | "des"
                    | "d"
                    | "la"
                    | "le"
                    | "les"
                    | "l"
                    | "da"
                    | "di"
                    | "del"
                    | "della"
                    | "delle"
                    | "degli"
                    | "dei"
                    | "el"
                    | "los"
                    | "las"
                    | "al"
                    | "au"
                    | "aux"
                    | "en"
                    | "a"
                    | "et"
                    | "y"
                    | "e"
                    | "o"
                    | "do"
                    | "dos"
                    | "das"
                    | "van"
                    | "von"
                    | "der"
                    | "den"
                    | "am"
                    | "im"
                    | "zum"
                    | "zur"
                    | "saint"
                    | "sainte"
                    | "st"
                    | "ste"
                    | "san"
                    | "santa"
                    | "santo"
                    | "general"
                    | "marechal"
                    | "colonel"
                    | "capitaine"
                    | "commandant"
                    | "docteur"
                    | "dr"
                    | "professeur"
                    | "president"
                    | "abbe"
                    | "pasteur"
                    | "pere"
                    | "don"
            )
        };
        let pfx_len: usize = q_toks[..common_prefix].iter().map(|t| t.len()).sum();
        let distinctive_len: usize = q_toks[1..common_prefix]
            .iter()
            .filter(|t| !is_non_distinctive_prefix_tok(t))
            .map(|t| t.len())
            .sum();
        let has_distinctive_word = q_toks[1..common_prefix]
            .iter()
            .any(|t| t.len() >= 4 && !is_non_distinctive_prefix_tok(t));
        if pfx_len >= 10 && distinctive_len >= 5 && has_distinctive_word {
            return Some(0.89);
        }
    }
    // 2. Shared distinctive trailing surname (`len >= 5`, e.g. `"jacquard"`, `"gambetta"`, `"hugo"`)
    //    with either abbreviated initials (`"ch"` -> `"charles"`, `"l"` -> `"louis"`) or 1–2
    //    inserted/omitted given names or titles (`"rue gambetta"` <-> `"rue leon gambetta"`).
    let q_last = *q_toks.last()?;
    let s_last = *s_toks.last()?;
    if q_last.len() >= 5 && q_last == s_last {
        let q_mid = &q_toks[1..q_toks.len() - 1];
        let s_mid = &s_toks[1..s_toks.len() - 1];
        if !q_mid.is_empty() && q_mid.len() == s_mid.len() {
            let all_prefix = q_mid
                .iter()
                .zip(s_mid.iter())
                .all(|(a, b)| b.starts_with(a) || a.starts_with(b));
            if all_prefix {
                return Some(0.91);
            }
        }
        let is_ordered_subseq = |short: &[&str], long: &[&str]| -> bool {
            let mut j = 0;
            for &tok in short {
                while j < long.len() && long[j] != tok && !long[j].starts_with(tok) {
                    j += 1;
                }
                if j >= long.len() {
                    return false;
                }
                j += 1;
            }
            true
        };
        if q_mid.len() < s_mid.len()
            && s_mid.len() - q_mid.len() <= 2
            && is_ordered_subseq(q_mid, s_mid)
        {
            return Some(0.89);
        }
        if s_mid.len() < q_mid.len()
            && q_mid.len() - s_mid.len() <= 2
            && is_ordered_subseq(s_mid, q_mid)
        {
            return Some(0.88);
        }
    }
    None
}

fn is_generic_poi_word(tok: &str) -> bool {
    matches!(
        tok,
        "station"
            | "stations"
            | "underground"
            | "tube"
            | "subway"
            | "metro"
            | "railway"
            | "train"
            | "rail"
            | "overground"
            | "dlr"
            | "bus"
            | "tram"
            | "line"
            | "airport"
            | "terminal"
            | "terminals"
            | "school"
            | "schools"
            | "elementary"
            | "middle"
            | "high"
            | "junior"
            | "senior"
            | "academy"
            | "charter"
            | "college"
            | "university"
            | "institute"
            | "center"
            | "centre"
            | "clinic"
            | "hospital"
            | "medical"
            | "health"
            | "care"
            | "dental"
            | "home"
            | "house"
            | "park"
            | "plaza"
            | "building"
            | "hall"
            | "ctr"
            | "elem"
            | "hosp"
            | "mun"
            | "muni"
            | "municipal"
            | "deportivo"
            | "centro"
            | "ecole"
            | "elementaire"
            | "maternelle"
            | "primaire"
            | "publique"
            | "emef"
            | "emei"
            | "ceip"
            | "profa"
            | "prof"
            | "professora"
            | "professor"
            | "pres"
            | "presidente"
            | "president"
            | "dr"
            | "doutor"
            | "doctor"
            | "da"
            | "de"
            | "do"
            | "das"
            | "dos"
            | "sr"
            | "sra"
            | "church"
            | "temple"
            | "hotel"
            | "inn"
            | "resort"
            | "apartments"
            | "apartment"
            | "housing"
            | "community"
            | "county"
            | "city"
            | "state"
            | "north"
            | "south"
            | "east"
            | "west"
            | "n"
            | "s"
            | "e"
            | "w"
            | "alternative"
            | "continuation"
            | "independent"
            | "study"
            | "adult"
            | "education"
            | "district"
            | "office"
            | "services"
            | "service"
            | "facility"
            | "facilities"
            | "group"
            | "inc"
            | "llc"
            | "corp"
            | "association"
            | "foundation"
            | "program"
            | "learning"
            | "prep"
            | "preparatory"
            | "public"
            | "private"
            | "unified"
            | "union"
            | "memorial"
            | "regional"
            | "family"
            | "rehabilitation"
            | "rehab"
            | "nursing"
            | "assisted"
            | "living"
    )
}

#[allow(clippy::too_many_arguments)]
fn try_focus_scoped_poi_rescue(
    reader: &IndexReader,
    tokens: &[String],
    interp: &Interpretation,
    amrs: &[Amr],
    entities_per_amr: &[Vec<EntityRecord>],
    all_ents: &[&EntityRecord],
    focus_center: (f64, f64),
    dlat: f64,
    dlon: f64,
    enforce_focus_s2: bool,
    focus_point: Option<(f64, f64)>,
    profile: RankingProfile,
    exact_amr_token_mask: u64,
    meaningful_token_count: f64,
    dropped_zip_penalty: f64,
    include_features: bool,
    matched_attrs: &[String],
    unit_mask: u64,
) -> Result<Option<SearchResult>> {
    let (fla, flo) = focus_center;

    // Treat ONLY exact container AMRs (`Locality`, `PostalCode`, `Region`, `Country`, `County`,
    // or Overture city+state placeholder like `"fresno ca"`) as already explained; weak fuzzy
    // non-container matches stay eligible to participate in the local POI name!
    let mut container_mask = 0u64;
    for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
        let is_city_state = amrs[amr_idx].exact
            && amrs[amr_idx].subseq.len >= 2
            && group
                .iter()
                .all(|e| e.source == Source::Overture && e.layer == Layer::Landmark)
            && amrs[amr_idx]
                .attr
                .norm
                .split_whitespace()
                .last()
                .is_some_and(|t| t.len() == 2 && t.bytes().all(|b| b.is_ascii_alphabetic()));
        if (amrs[amr_idx].exact && group.iter().any(|e| is_container_layer(e.layer)))
            || is_city_state
        {
            container_mask |= amrs[amr_idx].subseq.mask;
        }
    }

    // Collect non-container meaningful tokens (Latin words, CJK place words, or numeric landmark
    // qualifiers like `"101"` in `"台北101"` when paired with a CJK container).
    let has_cjk_container = tokens.iter().enumerate().any(|(i, t)| {
        i < 64 && (container_mask & (1u64 << i)) != 0 && texspace_text::contains_cjk(t)
    });
    let mut uncovered: Vec<&str> = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx >= 64 || ((container_mask | unit_mask) & (1u64 << idx)) != 0 {
            continue;
        }
        if is_stopword(tok) || is_unit_designator(tok) {
            continue;
        }
        if has_cjk_container && is_numeric_like(tok) && (2..=4).contains(&tok.len()) {
            uncovered.push(tok.as_str());
            continue;
        }
        if is_numeric_like(tok) || tok.chars().count() < 2 {
            continue;
        }
        if tok.chars().any(|c| c.is_alphabetic()) {
            uncovered.push(tok.as_str());
        }
    }
    if uncovered.is_empty() {
        return Ok(None);
    }

    let distinctive_q: Vec<&str> = uncovered
        .iter()
        .copied()
        .filter(|t| !is_generic_poi_word(t) && (t.chars().count() >= 3 || texspace_text::contains_cjk(t)))
        .collect();
    let q_str = uncovered.join(" ");
    if !has_cjk_container && q_str.len() < 5 {
        return Ok(None);
    }

    let is_intl_street_kw = |t: &str| {
        matches!(
            t,
            "st" | "ave"
                | "rd"
                | "blvd"
                | "dr"
                | "ln"
                | "way"
                | "pl"
                | "dajie"
                | "dadao"
                | "lu"
                | "jie"
                | "xiang"
                | "hutong"
                | "gonglu"
                | "daero"
                | "ro"
                | "gil"
                | "ulitsa"
                | "ul"
                | "prospekt"
                | "pereulok"
                | "bulvar"
                | "shosse"
                | "odos"
                | "leoforos"
                | "rehov"
                | "rechov"
                | "sderot"
                | "sharia"
                | "thanon"
                | "dori"
        )
    };
    let wants_street = uncovered.iter().any(|t| is_intl_street_kw(t));
    let layers: &[Layer] = if wants_street {
        &[Layer::Street, Layer::Campus, Layer::Landmark, Layer::Venue]
    } else {
        &[Layer::Campus, Layer::Landmark, Layer::Venue]
    };
    let fetch_cap = if wants_street { 6_000 } else { 1_200 };

    // Use SQLite `instr(lower(name), ...)` token-stem pre-filtering when distinctive ASCII
    // query tokens exist so megacities (São Paulo, Paris, Madrid, Chicago) never truncate at
    // `LIMIT 1_200` before reaching the target civic POI!
    let stem_storage: Vec<String> = {
        let mut sorted_d: Vec<&str> = distinctive_q
            .iter()
            .copied()
            .filter(|t| t.is_ascii() && t.len() >= 4)
            .collect();
        sorted_d.sort_by_key(|a| std::cmp::Reverse(a.len()));
        sorted_d
            .into_iter()
            .take(3)
            .map(|t| {
                // Use 4-char ASCII stem when token >= 5 chars so accented DB names (`Jaurès`,
                // `Jânio`) still match ASCII query stems (`jaur`, `ileu`, `salg`).
                if t.len() >= 6 {
                    t[..4].to_string()
                } else {
                    t.to_string()
                }
            })
            .collect()
    };
    let stem_refs: Vec<&str> = stem_storage.iter().map(String::as_str).collect();
    let local_pois = if !stem_refs.is_empty() && !wants_street && q_str.is_ascii() {
        let filtered = reader.fetch_local_entities_matching_tokens(
            layers,
            fla - dlat,
            flo - dlon,
            fla + dlat,
            flo + dlon,
            &stem_refs,
            600,
        )?;
        if !filtered.is_empty() {
            filtered
        } else {
            reader.fetch_local_entities_in_bbox(
                layers,
                fla - dlat,
                flo - dlon,
                fla + dlat,
                flo + dlon,
                fetch_cap,
            )?
        }
    } else {
        reader.fetch_local_entities_in_bbox(
            layers,
            fla - dlat,
            flo - dlon,
            fla + dlat,
            flo + dlon,
            fetch_cap,
        )?
    };
    if local_pois.is_empty() {
        return Ok(None);
    }

    let q_is_ascii = q_str.is_ascii();
    let mut best: Option<(&LocalEntityLite, f64, usize)> = None;
    let mut near_ties = 0usize;

    for ent in &local_pois {
        if enforce_focus_s2
            && interp
                .focus
                .intersect(&cover_point(ent.lat, ent.lon, 2_500.0, 4))
                .is_empty()
        {
            continue;
        }
        if !enforce_focus_s2 && haversine_meters(ent.lat, ent.lon, fla, flo) > 26_000.0 {
            continue;
        }
        let mut candidate_norms: Vec<String> = Vec::with_capacity(4);
        let base_norm = normalize_attribute(&ent.name);
        if base_norm.len() >= 4 {
            candidate_norms.push(base_norm);
        }
        if q_is_ascii && has_non_latin_script(&ent.name) {
            for rom in romanize_to_latin_variants(&ent.name) {
                if rom.len() >= 4 && !candidate_norms.contains(&rom) {
                    candidate_norms.push(rom);
                }
            }
        }
        if candidate_norms.is_empty() {
            continue;
        }

        // Pick the highest-similarity representation (native or deterministic Latin romanization).
        let mut best_cand_norm: Option<(String, Vec<String>, f64)> = None;
        for cn in candidate_norms {
            let toks: Vec<String> = cn
                .split_whitespace()
                .filter(|t| !is_stopword(t) && t.len() >= 2)
                .map(str::to_string)
                .collect();
            if toks.is_empty() {
                continue;
            }
            let cand_s = toks.join(" ");
            let sim = score_fuzzy_similarity(&q_str, &cand_s);
            if best_cand_norm.as_ref().is_none_or(|(_, _, prev)| sim > *prev) {
                best_cand_norm = Some((cand_s, toks, sim));
            }
        }
        let Some((_e_str, e_toks_owned, str_sim)) = best_cand_norm else {
            continue;
        };
        let e_toks: Vec<&str> = e_toks_owned.iter().map(String::as_str).collect();

        // Compute soft token recall on uncovered query tokens & precision on entity tokens
        // (exact, civic abbreviation equivalences, high-similarity fuzzy, or Double Metaphone).
        let is_civic_abbrev_pair = |a: &str, b: &str| -> bool {
            let pair = if a < b { (a, b) } else { (b, a) };
            matches!(
                pair,
                ("prof", "profa")
                    | ("prof", "professor")
                    | ("prof", "professora")
                    | ("profa", "professor")
                    | ("profa", "professora")
                    | ("pres", "president")
                    | ("pres", "presidente")
                    | ("center", "ctr")
                    | ("centre", "ctr")
                    | ("elem", "elementaire")
                    | ("elem", "elementary")
                    | ("hosp", "hospital")
                    | ("mun", "municipal")
                    | ("muni", "municipal")
                    | ("doctor", "dr")
                    | ("doutor", "dr")
                    | ("gen", "general")
                    | ("gov", "governador")
                    | ("gov", "governor")
                    | ("pref", "prefeito")
            )
        };
        let tok_match_score = |a: &str, b: &str| -> f64 {
            if a == b {
                1.0
            } else if is_civic_abbrev_pair(a, b) {
                0.92
            } else if a.len() >= 4 && b.len() >= 4 {
                let s = score_fuzzy_similarity(a, b);
                if s >= 0.82 {
                    s
                } else if s >= 0.65 && phonetic_match(a, b) {
                    0.86
                } else {
                    0.0
                }
            } else {
                0.0
            }
        };

        // Anti-hallucination guard: every distinctive proper-noun token in the query must appear
        // in the candidate local entity name (or >= 75% when there are 3+ distinctive tokens).
        let mut dist_matched = 0usize;
        let mut dist_sum = 0.0f64;
        for &dt in &distinctive_q {
            let best_m = e_toks
                .iter()
                .map(|&et| tok_match_score(dt, et))
                .fold(0.0f64, f64::max);
            if best_m > 0.0 {
                dist_matched += 1;
                dist_sum += best_m;
            }
        }

        let distinctive_ok = if distinctive_q.is_empty() {
            str_sim >= 0.88
        } else if distinctive_q.len() <= 2 {
            dist_matched == distinctive_q.len()
        } else {
            (dist_matched as f64) / (distinctive_q.len() as f64) >= 0.75
        };
        if !distinctive_ok {
            continue;
        }

        let mut q_matched = 0usize;
        let mut q_score_sum = 0.0f64;
        for &qt in &uncovered {
            let best_m = e_toks
                .iter()
                .map(|&et| tok_match_score(qt, et))
                .fold(0.0f64, f64::max);
            if best_m > 0.0 {
                q_matched += 1;
                q_score_sum += best_m;
            }
        }
        let q_recall = q_score_sum / (uncovered.len() as f64);

        let mut e_score_sum = 0.0f64;
        for &et in &e_toks {
            let best_m = uncovered
                .iter()
                .map(|&qt| tok_match_score(qt, et))
                .fold(0.0f64, f64::max);
            e_score_sum += best_m;
        }
        let e_prec = e_score_sum / (e_toks.len() as f64);

        // Require strong combined textual alignment so unrelated local shops cannot sneak in.
        let f1 = if q_recall + e_prec > 0.0 {
            2.0 * q_recall * e_prec / (q_recall + e_prec)
        } else {
            0.0
        };
        let single_distinctive_strong = distinctive_q.len() == 1
            && distinctive_q[0].len() >= 5
            && dist_matched == 1
            && q_recall >= 0.50
            && e_prec >= 0.45;
        let passes = str_sim >= 0.84
            || (f1 >= 0.62 && q_recall >= 0.60 && e_prec >= 0.45)
            || single_distinctive_strong;
        if !passes {
            continue;
        }

        let dist_avg = if !distinctive_q.is_empty() {
            dist_sum / (distinctive_q.len() as f64)
        } else {
            str_sim
        };
        let layer_bonus = match ent.layer {
            Layer::Campus | Layer::Landmark => 0.04,
            _ => 0.0,
        };
        let src_bonus = if ent.source != Source::Overture { 0.03 } else { 0.0 };
        let combined = str_sim.max(f1 * 0.72 + dist_avg * 0.25) + layer_bonus + src_bonus;

        match best {
            None => {
                best = Some((ent, combined, q_matched));
                near_ties = 1;
            }
            Some((prev_ent, prev_score, _)) => {
                if combined > prev_score + 0.03 {
                    best = Some((ent, combined, q_matched));
                    near_ties = 1;
                } else if (combined - prev_score).abs() <= 0.03 {
                    if prev_ent.name.eq_ignore_ascii_case(&ent.name) {
                        // Same street/place split across multiple segments: pick segment closest to city core.
                        if haversine_meters(ent.lat, ent.lon, fla, flo)
                            < haversine_meters(prev_ent.lat, prev_ent.lon, fla, flo)
                        {
                            best = Some((ent, combined, q_matched));
                        }
                    } else {
                        near_ties += 1;
                    }
                }
            }
        }
    }

    // Refuse ambiguous matches when many unrelated local POIs tie equally.
    if near_ties > 4 {
        return Ok(None);
    }
    let Some((ent, raw_sim, q_matched)) = best else {
        return Ok(None);
    };

    let sim = raw_sim.clamp(0.75, 0.96);
    // Count exact container tokens + matched POI tokens toward coverage.
    let covered_tokens = (container_mask.count_ones() as usize + q_matched.max(1)) as f64;
    let avg_text =
        (avg_text_score(&interp.amr_indices, amrs) * (interp.amr_indices.len() as f64) + sim)
            / ((interp.amr_indices.len() + 1) as f64);
    let overture_tiebreak = if ent.source == Source::Overture { 0.25 } else { 0.0 };
    let heuristic = compute_score(
        (covered_tokens / meaningful_token_count).min(1.0),
        avg_text,
        ent.layer.specificity_weight(),
        ent.popularity.max(0.4),
        interp.focus.area_steradians(),
        0.0,
        0.0,
        focus_point,
        (ent.lat, ent.lon),
    ) - dropped_zip_penalty
        - overture_tiebreak;
    let feats = build_rank_features(
        covered_tokens,
        meaningful_token_count,
        &interp.amr_indices,
        amrs,
        Some(sim),
        ent.layer.specificity_weight(),
        ent.popularity.max(0.4),
        interp.focus.area_steradians(),
        None,
        false,
        false,
        true,
        0.0,
        dropped_zip_penalty > 0.0,
        ent.source == Source::Overture,
        focus_point,
        (ent.lat, ent.lon),
        false,
    );
    let (mut score, confidence) = score_and_calibrate(heuristic, &feats);
    let cov_ratio = (covered_tokens / meaningful_token_count).min(1.0);
    score += profile_score_adjustment(
        profile,
        ent.layer,
        None,
        false,
        false,
        false,
        ent.popularity.max(0.4),
        0.0,
        cov_ratio,
        false,
    );
    // Mark container + rescued POI tokens as covered in diagnostics.
    let mut poi_cov_mask = container_mask;
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && uncovered.contains(&tok.as_str()) {
            poi_cov_mask |= 1u64 << idx;
        }
    }
    let (matched_tokens, unmatched_tokens, conflicting_tokens) =
        compute_token_diagnostics(tokens, poi_cov_mask, exact_amr_token_mask, unit_mask);
    let match_level = classify_match_level(ent.layer, None, false, false, !unmatched_tokens.is_empty());

    let label = append_context_label(reader, &ent.name, all_ents)?;
    let mut attrs = matched_attrs.to_vec();
    attrs.push(normalize_attribute(&ent.name));
    Ok(Some(SearchResult {
        entity_id: ent.entity_id,
        source: ent.source,
        layer: ent.layer,
        source_id: ent.source_id.clone(),
        name: ent.name.clone(),
        label,
        lat: ent.lat,
        lon: ent.lon,
        score,
        confidence,
        match_type: "entity".to_string(),
        match_level,
        housenumber: None,
        unit: None,
        apn: None,
        parcel_geometry: None,
        matched_attributes: attrs,
        matched_tokens,
        unmatched_tokens,
        conflicting_tokens,
        rank_features: include_features.then(|| feats.to_array().to_vec()),
        bbox: None,
        polygon: None,
        geometry: None,
        zoom: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_european_surname_swaps_and_roman_date_streets() {
        // Italian Surname-First <-> Given-First person-name street transpositions.
        assert_eq!(
            match_extended_prefix_street("via tibaldi gaetano", "via gaetano tibaldi"),
            Some(0.96)
        );
        assert_eq!(
            match_extended_prefix_street("via delleani lorenzo", "via lorenzo delleani"),
            Some(0.96)
        );
        assert_eq!(
            match_extended_prefix_street("via de gasperi alcide", "via alcide de gasperi"),
            Some(0.96)
        );

        // European Arabic <-> Roman calendar-date street numerals.
        assert_eq!(
            match_extended_prefix_street("via 24 maggio", "via xxiv maggio"),
            Some(0.96)
        );
        assert_eq!(
            match_extended_prefix_street("via 20 settembre", "via xx settembre"),
            Some(0.96)
        );
        assert_eq!(
            match_extended_prefix_street("via iv novembre", "via 4 novembre"),
            Some(0.96)
        );
        assert_eq!(
            match_extended_prefix_street("corso 22 marzo", "corso xxii marzo"),
            Some(0.96)
        );

        // Unrelated streets must still return None.
        assert_eq!(
            match_extended_prefix_street("via 24 maggio", "via 25 aprile"),
            None
        );
        assert_eq!(
            match_extended_prefix_street("via roma", "via milano"),
            None
        );
        // Generic Romance prepositions/articles/titles must NOT trigger Rule 1 prefix match.
        assert_eq!(
            match_extended_prefix_street("chemin de la chaumeny", "chemin de la duchesne"),
            None
        );
        assert_eq!(
            match_extended_prefix_street("rue du general de gaulle", "rue du general leclerc"),
            None
        );
        // Distinctive multi-token prefix extensions still match.
        assert_eq!(
            match_extended_prefix_street(
                "pl de leurope les fougeres",
                "pl de leurope jean monnet"
            ),
            Some(0.89)
        );
    }
}
