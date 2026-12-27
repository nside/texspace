//! Non-address / POI / admin / bare macro-admin candidate scoring and intra-shard grounding guard.

use std::collections::{HashMap, HashSet};

use texspace_spatial::{Footprint, geometry_to_compact_geojson, haversine_meters};
use texspace_text::query_parse::*;
use texspace_text::{
    is_bare_street_affix, is_international_postal_token, is_stopword, name_mentions_airport,
    normalize_attribute, strip_directional_affix,
};

use super::admin::*;
use super::helpers::{
    SOURCE_CANONICAL, is_airport_ancillary_name, is_airport_sub_facility_tok,
    is_canonical_airport_duplicate, is_commercial_or_overture_poi, is_iata_query,
    is_short_name_particle, span_crosses_clause_break,
};
use super::house::{snap_addrs_to_postcode, snap_street_to_anchor};
use super::rank::*;
use super::search::{InterpScoreCtx, ShardScoreCtx};
use super::search_poi_expand::snap_street_to_colocated_poi;
use super::types::*;
use crate::codec::NO_ADMIN;
use crate::format::*;

type AmrScoredGroup<'a> = (usize, f64, Vec<(&'a TxgEntity, f64)>);

struct PlaceFlags {
    is_iata: bool,
    query_is_ascii: bool,
    is_standalone_bare_place: bool,
    has_bogus_major_city_non_admin: bool,
    pure_admin_multi: bool,
    has_lead_exact_poi: bool,
}

/// 2. Non-address / POI / station / street / admin candidate emission.
pub(super) fn emit_place_candidates(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    candidates: &mut Vec<TxgHit>,
) {
    let is_iata = is_iata_query(sctx.tokens)
        && (sctx.has_cross_shard_canonical_iata || sctx.query_mentions_airport);
    let q_norm = normalize_attribute(sctx.trimmed);
    let query_is_ascii = sctx.tokens.iter().all(|t| t.is_ascii());
    let is_standalone_bare_place = ictx.interp.amr_indices.len() == 1
        && ictx.unmapped_hns.is_empty()
        && !is_iata
        && !attr_has_street_suffix(&sctx.amrs[ictx.interp.amr_indices[0]].row.norm);
    let has_bogus_major_city_non_admin = sctx.first_comma_tok >= 1
        && ictx
            .interp
            .amr_indices
            .iter()
            .zip(ictx.entities_per_amr.iter())
            .any(|(&ai, grp)| {
                sctx.amrs[ai].start >= sctx.first_comma_tok
                    && sctx.shard_major_city_norms.contains(&sctx.amrs[ai].row.norm)
                    && !grp.is_empty()
                    && !grp.iter().any(|e| is_admin_or_subadmin_layer(e.layer))
            });
    let pure_admin_multi = !is_standalone_bare_place
        && ictx.unmapped_hns.is_empty()
        && ictx.interp.amr_indices.len() >= 2
        && ictx
            .entities_per_amr
            .iter()
            .filter(|g| g.iter().any(|e| e.layer == LAYER_LOCALITY))
            .count()
            == 1
        && ictx.entities_per_amr.iter().all(|g| {
            !g.is_empty()
                && g.iter().any(|e| is_macro_admin_layer(e.layer))
                && !g.iter().any(|e| e.layer == LAYER_POSTALCODE)
        });
    let has_lead_exact_poi = !is_standalone_bare_place
        && ictx.unmapped_hns.is_empty()
        && ictx
            .interp
            .amr_indices
            .iter()
            .zip(ictx.entities_per_amr.iter())
            .any(|(&ai, grp)| {
                sctx.amrs[ai].start == 0
                    && sctx.amrs[ai].exact
                    && !grp.iter().any(|e| is_admin_or_subadmin_layer(e.layer))
                    && grp.iter().any(|e| {
                        is_poi_layer(e.layer)
                            && ictx.anchor_center.is_none_or(|(ala, alo)| {
                                e.layer != LAYER_VENUE
                                    || haversine_meters(ala, alo, e.lat, e.lon) <= 15_000.0
                            })
                    })
            });

    let flags = PlaceFlags {
        is_iata,
        query_is_ascii,
        is_standalone_bare_place,
        has_bogus_major_city_non_admin,
        pure_admin_multi,
        has_lead_exact_poi,
    };

    let interp_conflicting =
        collect_conflicting_tokens(sctx.tokens, ictx.verified_mask, sctx.unit_mask);
    let mut per_amr_scored: Vec<AmrScoredGroup<'_>> = Vec::new();
    for (&amr_idx, group) in ictx
        .interp
        .amr_indices
        .iter()
        .zip(ictx.entities_per_amr.iter())
    {
        if group.is_empty() {
            continue;
        }
        let amr_area_sr = sctx.amrs[amr_idx]
            .row
            .footprint
            .area_steradians()
            .max(1e-10);
        let grp_scored =
            score_amr_entity_group(sctx, ictx, &flags, amr_idx, group, &interp_conflicting);
        per_amr_scored.push((amr_idx, amr_area_sr, grp_scored));
    }

    let scored_ents = rank_amr_groups(&flags, per_amr_scored);
    let query_has_street_hint = sctx
        .tokens
        .iter()
        .any(|t| is_bare_street_affix(t) || attr_has_street_suffix(t));
    let query_has_airport_sub_facility = sctx.query_mentions_airport
        && sctx
            .tokens
            .iter()
            .any(|t| is_airport_sub_facility_tok(t.as_str()));

    for (primary, primary_amr_idx, ent_bonus, is_rural_broader_pc) in scored_ents {
        let (lat, lon) = if primary.layer == LAYER_STREET {
            resolve_street_entity_point(sctx, ictx, primary, &interp_conflicting)
        } else {
            (primary.lat, primary.lon)
        };
        let mut comps = resolve_txg_admin_for_entity(
            sctx.macros,
            sctx.locals,
            lat,
            lon,
            primary.parent_admins,
            NO_ADMIN,
        );
        let primary_norm = normalize_attribute(&primary.name);
        let (admin_agree, has_matched_local_admin, local_admin_agree) =
            if flags.is_standalone_bare_place {
                (0.0, false, false)
            } else {
                let other_admins: Vec<&TxgEntity> = ictx
                    .all_matched_ents
                    .iter()
                    .copied()
                    .filter(|e| {
                        e.hilbert_id != primary.hilbert_id
                            && normalize_attribute(&e.name) != primary_norm
                    })
                    .collect();
                let local_admins: Vec<&TxgEntity> = other_admins
                    .iter()
                    .copied()
                    .filter(|e| matches!(e.layer, LAYER_LOCALITY..=LAYER_POSTALCODE))
                    .collect();
                let has_local = !local_admins.is_empty();
                let primary_subloc = sublocality_name(sctx.macros, primary);
                let local_ok = has_local
                    && (admin_agreement_bonus_with_sub(&local_admins, &comps, primary_subloc)
                        > 0.0
                        || local_admins.iter().any(|la| {
                            let rad = if matches!(
                                la.layer,
                                LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD
                            ) {
                                4_000.0
                            } else {
                                11_000.0
                            };
                            haversine_meters(lat, lon, la.lat, la.lon) <= rad
                        }));
                (
                    admin_agreement_bonus_with_sub(&other_admins, &comps, primary_subloc) * 0.55,
                    has_local,
                    local_ok,
                )
            };

        // Cross-comma thematic namesake guard.
        let primary_amr = &sctx.amrs[primary_amr_idx];
        let cross_comma_thematic_pen = if is_poi_layer(primary.layer)
            && !(primary.layer == LAYER_CAMPUS && sctx.query_mentions_airport)
            && primary_amr.len >= 2
        {
            compute_cross_comma_thematic_pen(sctx, primary, primary_amr, &comps)
        } else {
            0.0
        };
        let bogus_city_pen = if flags.has_bogus_major_city_non_admin {
            -6.5
        } else {
            0.0
        };
        let is_iata_airport_dup = flags.is_iata
            && primary.source != SOURCE_CANONICAL
            && matches!(primary.layer, LAYER_CAMPUS | LAYER_LANDMARK)
            && name_mentions_airport(&primary.name)
            && sctx.shard_canonical_airports.iter().any(|(_, cla, clo)| {
                let d = haversine_meters(lat, lon, *cla, *clo);
                d > 1_500.0 && d <= 75_000.0
            });
        let canon_airport_adj = if (sctx.query_mentions_airport || flags.is_iata)
            && primary.layer == LAYER_CAMPUS
        {
            if primary.source != SOURCE_CANONICAL {
                if is_iata_airport_dup
                    || is_canonical_airport_duplicate(
                        &primary_norm,
                        lat,
                        lon,
                        sctx.shard_canonical_airports,
                    )
                {
                    -5.5
                } else {
                    0.0
                }
            } else if sctx.query_mentions_airport
                && sctx.first_comma_tok >= 2
                && name_mentions_airport(&primary.name)
                && sctx
                    .shard_city_anchors
                    .iter()
                    .any(|&(cla, clo)| haversine_meters(lat, lon, cla, clo) <= 75_000.0)
            {
                2.4
            } else {
                0.0
            }
        } else if is_iata_airport_dup {
            -5.5
        } else if sctx.query_mentions_airport
            && primary.layer == LAYER_LANDMARK
            && !query_has_airport_sub_facility
        {
            -2.5
        } else {
            0.0
        };

        let conflicting_toks = interp_conflicting.clone();
        let cand_ctx = PlaceCandMetrics {
            primary,
            primary_norm: &primary_norm,
            lat,
            lon,
            admin_agree,
            has_matched_local_admin,
            local_admin_agree,
            query_has_street_hint,
            conflicting_len: conflicting_toks.len(),
        };
        let ent_anchor_bonus = compute_place_anchor_bonus(sctx, ictx, &flags, &cand_ctx);
        enrich_components_from_matched(
            &mut comps,
            ictx.all_matched_ents,
            sctx.si,
            sctx.macros,
            sctx.macro_poly_by_idx,
            primary.parent_admins[3],
            (lat, lon),
        );
        comps.clamp_to_layer(primary.layer, primary.name.clone());

        let name_uncovered_bonus =
            if !conflicting_toks.is_empty() && !is_container_layer(primary.layer) {
                let pwords: Vec<&str> = primary_norm.split_whitespace().collect();
                let matched_extra = conflicting_toks
                    .iter()
                    .filter(|ct| pwords.contains(&ct.as_str()))
                    .count();
                ((matched_extra as f64) * 0.35).min(0.70)
            } else {
                0.0
            };

        let coverage = (ictx.verified_mask.count_ones() as f64).min(sctx.meaningful_count)
            / sctx.meaningful_count;
        let label = format_address_label(&primary.name, &comps);
        let (bbox, geometry) = lookup_macro_poly_bounds(sctx, primary, &primary_norm);

        let is_multiword_primary_poi = flags.is_standalone_bare_place
            && primary.source == SOURCE_CANONICAL
            && !sctx
                .cross_shard_macro_admin_norms
                .contains(sctx.amrs[ictx.interp.amr_indices[0]].row.norm.as_str())
            && ((sctx.amrs[ictx.interp.amr_indices[0]].len >= 2 && is_poi_layer(primary.layer))
                || (primary.layer == LAYER_CAMPUS && sctx.tokens.len() >= 2))
            && !ictx.entities_per_amr[0]
                .iter()
                .any(|e| is_admin_or_subadmin_layer(e.layer));

        let entity_prior = compute_place_entity_prior(
            ictx,
            &cand_ctx,
            ent_bonus,
            name_uncovered_bonus,
            ent_anchor_bonus,
            is_rural_broader_pc,
        );
        let piecewise_macro_split_pen = if sctx.clause_break_mask == 0
            && ictx.unmapped_hns.is_empty()
            && sctx.tokens.len() >= 2
            && ictx.interp.amr_indices.len() >= 2
            && sctx.cross_shard_major_macro_norms.contains(q_norm.as_str())
            && !is_admin_or_subadmin_layer(primary.layer)
        {
            -4.5
        } else {
            0.0
        };
        let (score, mut confidence, rank_features) = score_candidate_with_features(&ScoreInputs {
            coverage,
            idf_sum: if flags.is_standalone_bare_place && !is_multiword_primary_poi {
                8.0
            } else if is_multiword_primary_poi {
                ictx.verified_idf
                    .max(8.0 + (sctx.amrs[ictx.interp.amr_indices[0]].len as f64) * 2.2)
            } else if flags.pure_admin_multi && is_macro_admin_layer(primary.layer) {
                (ictx.interp.amr_indices.len() as f64) * 12.32
            } else {
                ictx.verified_idf
            },
            compactness: if flags.is_standalone_bare_place && !is_multiword_primary_poi {
                0.5
            } else if is_multiword_primary_poi {
                ictx.compactness.max(1.4)
            } else {
                ictx.compactness
            },
            entity_prior,
            precision_boost: cross_comma_thematic_pen
                + bogus_city_pen
                + canon_airport_adj
                + piecewise_macro_split_pen,
            admin_agree,
            anchor_bonus: ent_anchor_bonus,
            avg_text_score: ictx.avg_text_score,
            min_text_score: ictx.min_text_score,
            exact_amr_ratio: ictx.exact_amr_ratio,
            focus_bias: focus_proximity_bias(sctx.focus_pt, lat, lon),
            dropped_zip_penalty: ictx.dropped_zip_penalty,
            conflicting_count: conflicting_toks.len(),
            match_level: layer_name(primary.layer),
            specificity: if is_rural_broader_pc {
                layer_specificity_weight(LAYER_LOCALITY) - 0.04
            } else {
                layer_specificity_weight(primary.layer)
            },
            popularity: primary.popularity(),
            num_amrs: ictx.interp.amr_indices.len(),
            is_overture: is_commercial_or_overture_poi(primary) && is_poi_layer(primary.layer),
            has_unmapped_hn: !ictx.unmapped_hns.is_empty(),
            ..ScoreInputs::default()
        });

        apply_ungrounded_confidence_caps(sctx, ictx, &flags, &cand_ctx, &mut confidence);

        candidates.push(TxgHit {
            label,
            name: primary.name.clone(),
            lat,
            lon,
            layer: layer_name(primary.layer).to_string(),
            match_level: layer_name(primary.layer).to_string(),
            confidence,
            score,
            shard_id: sctx.shard_id.to_string(),
            unit: sctx.unit_display.map(str::to_string),
            postcode: comps.postcode.clone(),
            matched_tokens: ictx.matched_toks.to_vec(),
            conflicting_tokens: conflicting_toks,
            components: Some(comps),
            bbox,
            geometry,
            rank_features,
            ..TxgHit::default()
        });
    }
}

/// 2b. Standalone macro-admin fallback/elevation from lazily fetched TXS4 `MACRO_POLY` blocks.
pub(super) fn emit_bare_macro_admin_candidates(
    sctx: &ShardScoreCtx<'_>,
    bare_admins: &[(u32, bool, TxgAdmin, Vec<TxgAdmin>)],
    candidates: &mut Vec<TxgHit>,
) {
    if bare_admins.is_empty() {
        return;
    }
    let q_norm = normalize_attribute(sctx.trimmed);
    for (_ai, exact_admin, admin, enclosing) in bare_admins {
        let exact_admin = *exact_admin;
        let mut comps = if let Some(ent) = sctx.ent_map.values().find(|e| {
            e.layer == admin.layer
                && e.name.eq_ignore_ascii_case(&admin.name)
                && haversine_meters(e.lat, e.lon, admin.lat, admin.lon) <= 50_000.0
        }) {
            resolve_txg_admin_for_entity(
                sctx.macros,
                sctx.locals,
                admin.lat,
                admin.lon,
                ent.parent_admins,
                NO_ADMIN,
            )
        } else {
            resolve_txg_admin_for_point(enclosing, sctx.locals, admin.lat, admin.lon)
        };
        comps.clamp_to_layer(admin.layer, admin.name.clone());
        let label = format_address_label(&admin.name, &comps);
        let bbox = admin.geometry.as_ref().and_then(admin_geom_bbox);
        let geometry = admin
            .geometry
            .as_ref()
            .and_then(|g| geometry_to_compact_geojson(g, 16));
        let pop = admin.popularity();
        let high_pop = pop >= 0.75;
        let ent_bonus = 2.5
            + pop * 3.8
            + match (exact_admin, high_pop) {
                (true, true) => 3.2,
                (true, false) => 1.8,
                (false, true) => 2.4,
                (false, false) => 1.4,
            }
            + 0.8
            + (sctx.tokens.len() as f64).min(4.0) * 0.35;
        let text_s = if exact_admin {
            1.0
        } else if high_pop {
            0.96
        } else {
            0.92
        };
        let (score, confidence, rank_features) = score_candidate_with_features(&ScoreInputs {
            coverage: 1.0,
            idf_sum: 8.0,
            compactness: 0.5,
            entity_prior: ent_bonus * 0.45,
            avg_text_score: text_s,
            min_text_score: text_s,
            exact_amr_ratio: if exact_admin {
                1.0
            } else if high_pop {
                0.95
            } else {
                0.75
            },
            focus_bias: focus_proximity_bias(sctx.focus_pt, admin.lat, admin.lon),
            match_level: layer_name(admin.layer),
            specificity: layer_specificity_weight(admin.layer),
            popularity: pop,
            num_amrs: 1,
            ..ScoreInputs::default()
        });
        candidates.push(TxgHit {
            label,
            name: admin.name.clone(),
            lat: admin.lat,
            lon: admin.lon,
            layer: layer_name(admin.layer).to_string(),
            match_level: layer_name(admin.layer).to_string(),
            confidence,
            score,
            shard_id: sctx.shard_id.to_string(),
            matched_tokens: vec![q_norm.clone()],
            components: Some(comps),
            bbox,
            geometry,
            rank_features,
            ..TxgHit::default()
        });
    }
}

/// Intra-shard grounded-locality guard: prevents an ungrounded remote street/POI from outranking a
/// true local city/postcode when another candidate cleanly grounds unmatched locality/postcode tokens.
pub(super) fn apply_txg_intra_shard_grounding_guard(
    results: &mut [TxgHit],
    known_countries: &HashMap<String, (bool, Vec<String>)>,
) {
    let is_postal_tok = |tok: &str| -> bool {
        (tok.len() == 5 && tok.bytes().all(|b| b.is_ascii_digit()))
            || is_international_postal_token(tok)
    };

    let mut grounded_local: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_addr_pc: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    type MacroPhraseAnchor = (Vec<String>, Vec<(f64, f64)>, Vec<String>);
    let mut grounded_macro: HashMap<String, MacroPhraseAnchor> = HashMap::new();
    let mut grounded_macro_attrs: HashSet<String> = HashSet::new();
    let mut grounded_country_phrases: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();

    // Pass 1: derive macro & country-name grounding from `country` / `region` hits and from
    // archive-verified `LAYER_COUNTRY` AMRs matched on confident hits, while excluding any name
    // that also acts as a `locality` (city-states) from broad-country suppression.
    let mut locality_names: HashSet<String> = HashSet::new();
    for r in results.iter() {
        if r.layer == "locality" {
            let ln = normalize_attribute(&r.name);
            if !ln.is_empty() {
                locality_names.insert(ln);
            }
        }
        if let Some(loc) = r.components.as_ref().and_then(|c| c.locality.as_deref()) {
            let ln = normalize_attribute(loc);
            if !ln.is_empty() {
                locality_names.insert(ln);
            }
        }
    }

    let is_word_groundable = |tok: &str| -> bool {
        !tok.bytes().any(|b| b.is_ascii_digit())
            && (tok.chars().count() >= 4
                || (texspace_text::contains_cjk(tok) && tok.chars().count() >= 2))
    };
    let mut record_country_phrase = |phrase: &str, canonical: &str| {
        if canonical.is_empty() || attr_has_street_suffix(phrase) {
            return;
        }
        let words: Vec<String> = phrase
            .split_whitespace()
            .filter(|w| !is_stopword(w) && w.chars().count() >= 2)
            .map(str::to_string)
            .collect();
        if words.is_empty() || (words.len() == 1 && !is_word_groundable(&words[0])) {
            return;
        }
        let entry = grounded_country_phrases
            .entry(phrase.to_string())
            .or_insert_with(|| (words, Vec::new()));
        if !entry.1.iter().any(|x| x == canonical) {
            entry.1.push(canonical.to_string());
        }
        if let Some((_, known_cns)) = known_countries.get(phrase) {
            for kcn in known_cns {
                if !entry.1.iter().any(|x| x == kcn) {
                    entry.1.push(kcn.clone());
                }
            }
        }
    };

    let mut broad_countries: HashSet<String> = known_countries
        .iter()
        .filter(|(_, (is_broad, _))| *is_broad)
        .map(|(attr, _)| attr.clone())
        .collect();
    for r in results.iter() {
        if r.layer == "country" {
            let is_broad_box = r.bbox.is_some_and(|[la0, lo0, la1, lo1]| {
                haversine_meters(la0, lo0, la1, lo1) > 500_000.0
            });
            if is_broad_box {
                let cname = normalize_attribute(&r.name);
                if !cname.is_empty() && !locality_names.contains(&cname) {
                    broad_countries.insert(cname);
                }
            }
        }
        if r.confidence >= 0.15 && matches!(r.layer.as_str(), "country" | "region") {
            let r_norm = normalize_attribute(&r.name);
            if !r_norm.is_empty() && !locality_names.contains(&r_norm) {
                grounded_macro_attrs.insert(r_norm.clone());
            }
            let cname = (r.layer == "country").then_some(r_norm.as_str());
            for t in &r.matched_tokens {
                if attr_has_street_suffix(t) {
                    continue;
                }
                let is_own_macro_tok = r.matched_tokens.len() == 1
                    || t.as_str() == r_norm.as_str()
                    || (r.layer == "country" && known_countries.contains_key(t.as_str()));
                if !is_own_macro_tok {
                    continue;
                }
                if !locality_names.contains(t.as_str()) {
                    grounded_macro_attrs.insert(t.clone());
                }
                if let Some(cn) = cname {
                    record_country_phrase(t, cn);
                }
                let words: Vec<String> = t
                    .split_whitespace()
                    .filter(|w| is_word_groundable(w))
                    .map(str::to_string)
                    .collect();
                if !words.is_empty() {
                    let entry = grounded_macro
                        .entry(t.clone())
                        .or_insert_with(|| (words, Vec::new(), Vec::new()));
                    entry.1.push((r.lat, r.lon));
                    if !r_norm.is_empty() && !entry.2.iter().any(|x| x == &r_norm) {
                        entry.2.push(r_norm.clone());
                    }
                    if r.layer == "country" {
                        if let Some((_, cns)) = known_countries.get(t.as_str()) {
                            for cn in cns {
                                if !entry.2.iter().any(|x| x == cn) {
                                    entry.2.push(cn.clone());
                                }
                            }
                        }
                    }
                }
            }
        } else if r.confidence >= 0.25 && !known_countries.is_empty() {
            // Even when no bare `country` hit was emitted, an address/locality/POI hit whose
            // own `components.country` agrees with a matched `LAYER_COUNTRY` AMR grounds that
            // country phrase for exact cross-country contradiction checks.
            if let Some(rc) = r
                .components
                .as_ref()
                .and_then(|c| c.country.as_deref())
                .map(normalize_attribute)
                .filter(|s| !s.is_empty())
            {
                for t in &r.matched_tokens {
                    if let Some((_, cnames)) = known_countries.get(t.as_str()) {
                        if cnames.iter().any(|cn| cn == &rc) {
                            record_country_phrase(t, &rc);
                        }
                    }
                }
            }
        }
    }

    let is_country_attr = |a: &str| -> bool {
        (a.len() == 2 && a.bytes().all(|b| b.is_ascii_alphabetic()))
            || broad_countries.contains(a)
    };
    let is_groundable_tok = |tok: &str| -> bool {
        !is_country_attr(tok) && (is_word_groundable(tok) || is_postal_tok(tok))
    };
    let has_country_mismatch = |r: &TxgHit| -> bool {
        if r.layer == "country" || grounded_country_phrases.is_empty() {
            return false;
        }
        let Some(rc) = r
            .components
            .as_ref()
            .and_then(|c| c.country.as_deref())
            .map(normalize_attribute)
            .filter(|s| !s.is_empty())
        else {
            return false;
        };
        grounded_country_phrases.values().any(|(words, cns)| {
            !words.is_empty()
                && !cns.is_empty()
                && cns.iter().all(|cn| cn != &rc)
                && words
                    .iter()
                    .all(|w| r.conflicting_tokens.iter().any(|u| u == w))
        })
    };

    // Pass 2: extract local grounding anchors (skipping wrong-country hits & broad country attrs).
    for r in results.iter() {
        if r.confidence < 0.25 || has_country_mismatch(r) {
            continue;
        }
        if matches!(r.layer.as_str(), "locality" | "macrohood" | "postalcode") {
            for t in &r.matched_tokens {
                if is_country_attr(t) {
                    continue;
                }
                for tok in t.split_whitespace() {
                    if is_groundable_tok(tok) {
                        grounded_local
                            .entry(tok.to_string())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                }
            }
        } else if matches!(
            r.layer.as_str(),
            "street" | "address" | "parcel" | "venue" | "landmark"
        ) && r
            .matched_tokens
            .iter()
            .filter(|a| !is_country_attr(a))
            .count()
            >= 2
        {
            let pnorm = normalize_attribute(&r.name);
            let st_norm = r
                .components
                .as_ref()
                .and_then(|c| c.street.as_deref())
                .map(normalize_attribute);
            let is_addr_like = matches!(r.layer.as_str(), "street" | "address" | "parcel");
            let mut self_norms: Vec<String> = vec![pnorm.clone()];
            if let Some(ref st) = st_norm {
                self_norms.push(st.clone());
            }
            if texspace_text::has_non_latin_script(&r.name) {
                self_norms.extend(texspace_text::romanize_to_latin_variants(&r.name));
            }
            if let Some(raw_st) = r.components.as_ref().and_then(|c| c.street.as_deref()) {
                if texspace_text::has_non_latin_script(raw_st) {
                    self_norms.extend(texspace_text::romanize_to_latin_variants(raw_st));
                }
            }
            let is_self_name_attr = |a: &str| -> bool {
                self_norms.iter().any(|sn| {
                    *a == *sn
                        || a.split_whitespace()
                            .all(|w| sn.split_whitespace().any(|sw| sw == w))
                })
            };
            for a in &r.matched_tokens {
                if is_country_attr(a)
                    || is_self_name_attr(a)
                    || attr_has_street_suffix(a)
                    || a.split_whitespace().any(is_bare_street_affix)
                {
                    continue;
                }
                for tok in a.split_whitespace() {
                    if is_groundable_tok(tok) {
                        grounded_local
                            .entry(tok.to_string())
                            .or_default()
                            .push((r.lat, r.lon));
                        if is_addr_like && is_postal_tok(tok) {
                            grounded_addr_pc
                                .entry(tok.to_string())
                                .or_default()
                                .push((r.lat, r.lon));
                        }
                    }
                }
            }
        }
    }
    if grounded_local.is_empty()
        && grounded_macro.is_empty()
        && grounded_country_phrases.is_empty()
    {
        return;
    }

    for r in results.iter_mut() {
        if r.shard_id == "direct" || r.shard_id.starts_with("overlay:") {
            continue;
        }

        // Exact country-contradiction guard first (cheapest check, early continue).
        if has_country_mismatch(r) {
            r.score -= 6.5;
            r.confidence *= 0.45;
            continue;
        }

        let is_macro_attr = |a: &str| -> bool {
            !attr_has_street_suffix(a)
                && (is_country_attr(a)
                    || (grounded_macro_attrs.contains(a)
                        && !a.split_whitespace().any(|w| grounded_local.contains_key(w))))
        };
        let unique_specific: HashSet<&str> = r
            .matched_tokens
            .iter()
            .map(String::as_str)
            .filter(|a| !is_macro_attr(a))
            .collect();
        let is_macro_layer = matches!(r.layer.as_str(), "country" | "region");
        let comp_satisfies = |u: &str| -> bool {
            let Some(c) = r.components.as_ref() else {
                return false;
            };
            let matches_field = |opt: Option<&str>, allow_compact: bool| -> bool {
                opt.is_some_and(|raw| {
                    let nf = normalize_attribute(raw);
                    nf == u
                        || nf.split_whitespace().any(|w| w == u)
                        || (allow_compact && nf.replace(' ', "") == u)
                })
            };
            matches_field(c.locality.as_deref(), false)
                || matches_field(c.neighbourhood.as_deref(), false)
                || matches_field(c.county.as_deref(), false)
                || (u.len() >= 3
                    && u.bytes().any(|b| b.is_ascii_digit())
                    && matches_field(c.postcode.as_deref(), true))
        };

        // Single pass over `r.conflicting_tokens` computing min distance to grounded local coords
        // once per token (replaces 4 separate repeated haversine loops!).
        let mut dropped_10 = 0usize;
        let mut dropped_15 = 0usize;
        let mut dropped_35 = 0usize;
        let mut dropped_100 = 0usize;
        let mut dropped_pc_25 = 0usize;
        let mut dropped_macro_500 = 0usize;

        for u in &r.conflicting_tokens {
            if let Some(coords) = grounded_local.get(u.as_str()) {
                let min_d = coords
                    .iter()
                    .map(|&(gla, glo)| haversine_meters(r.lat, r.lon, gla, glo))
                    .fold(f64::INFINITY, f64::min);
                // Within the same metro area (<= 80 km), a token already satisfied by `r.components`
                // (e.g. outer suburb of a sprawling city) is not a dropped-locality conflict; beyond
                // 80 km it may be a homonymous city in another state/region and must still be checked.
                if min_d <= 80_000.0 && comp_satisfies(u) {
                    continue;
                }
                if min_d > 10_000.0 {
                    dropped_10 += 1;
                }
                if !(is_macro_layer && is_postal_tok(u)) {
                    if min_d > 15_000.0 {
                        dropped_15 += 1;
                    }
                    if min_d > 35_000.0 {
                        dropped_35 += 1;
                    }
                    if min_d > 100_000.0 {
                        dropped_100 += 1;
                    }
                }
            }
            if !is_macro_layer && r.layer != "postalcode" {
                if let Some(coords) = grounded_addr_pc.get(u.as_str()) {
                    if coords
                        .iter()
                        .all(|&(gla, glo)| haversine_meters(r.lat, r.lon, gla, glo) > 25_000.0)
                    {
                        dropped_pc_25 += 1;
                    }
                }
            }
        }
        if r.layer == "postalcode" && !grounded_macro.is_empty() {
            let r_reg = r
                .components
                .as_ref()
                .and_then(|c| c.region.as_deref())
                .map(normalize_attribute)
                .unwrap_or_default();
            let r_ctry = r
                .components
                .as_ref()
                .and_then(|c| c.country.as_deref())
                .map(normalize_attribute)
                .unwrap_or_default();
            for (words, coords, cnames) in grounded_macro.values() {
                if words.is_empty()
                    || !words
                        .iter()
                        .all(|w| r.conflicting_tokens.iter().any(|u| u == w))
                {
                    continue;
                }
                let macro_agrees = (!r_reg.is_empty() && cnames.iter().any(|cn| cn == &r_reg))
                    || (!r_ctry.is_empty() && cnames.iter().any(|cn| cn == &r_ctry));
                if macro_agrees {
                    continue;
                }
                if coords
                    .iter()
                    .all(|&(gla, glo)| haversine_meters(r.lat, r.lon, gla, glo) > 500_000.0)
                {
                    dropped_macro_500 += 1;
                }
            }
        }

        if unique_specific.len() <= 1 {
            if dropped_100 >= 1 || dropped_macro_500 >= 1 {
                let cnt = dropped_100.max(dropped_macro_500) as f64;
                r.score -= (6.5 + 1.0 * cnt).min(9.0);
                r.confidence *= 0.45;
            } else if r.layer != "campus" && (dropped_15 >= 2 || dropped_35 >= 1) {
                let cnt = dropped_15.max(dropped_35) as f64;
                r.score -= (3.2 + 0.8 * cnt).min(5.5);
            } else if r.layer == "venue" && dropped_15 >= 1 {
                r.score -= 2.5;
            } else if r.layer == "venue" && r.conflicting_tokens.len() >= 3 && dropped_10 >= 1 {
                r.score -= 2.2;
            }
        } else if (r.layer != "campus" && dropped_35 >= 2) || dropped_pc_25 >= 1 {
            let cnt = dropped_35.max(dropped_pc_25) as f64;
            r.score -= (3.5 + 0.8 * (cnt - 1.0)).min(5.5);
        } else if unique_specific.len() <= 2
            && r.layer == "venue"
            && r.conflicting_tokens.len() >= 3
            && dropped_10 >= 1
        {
            r.score -= 2.2;
        }
    }
}

struct GroupCtx<'a> {
    amr: &'a super::house::MatchedAmr,
    amr_norm: &'a str,
    group: &'a [&'a TxgEntity],
    amr_rarity: f64,
    has_suffix: bool,
    has_admin_division: bool,
    has_exact_name_admin: bool,
    has_major_macro_admin: bool,
    has_canonical_landmark: bool,
    has_canonical_venue: bool,
    demote_bare_street: bool,
    has_local_admin_or_place: bool,
    has_local_admin_division: bool,
    has_exact_name_venue: bool,
    has_any_street_in_interp: bool,
    amr_crosses_comma: bool,
    interp_has_locality: bool,
    is_fine_pc_amr: bool,
    rural_pc_vs_loc_pen: f64,
}

fn compute_exact_name_score(
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    gctx: &GroupCtx<'_>,
    e: &TxgEntity,
    en: &str,
    branch_context_hits: usize,
) -> f64 {
    let name_has_non_latin = e.name.chars().any(|c| {
        !c.is_ascii()
            && !('\u{00C0}'..='\u{024F}').contains(&c)
            && !('\u{1E00}'..='\u{1EFF}').contains(&c)
    });
    let same_script = !(flags.query_is_ascii && name_has_non_latin);
    let rom_exact = !same_script
        && gctx.amr.exact
        && texspace_text::romanize_to_latin_variants(&e.name)
            .iter()
            .any(|r| r == gctx.amr_norm);
    let rom_street_nodir = !same_script
        && gctx.amr.exact
        && e.layer == LAYER_STREET
        && texspace_text::romanize_to_latin_variants(&e.name)
            .iter()
            .any(|r| strip_directional_affix(r).as_deref() == Some(gctx.amr_norm));
    let is_airport =
        matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS) && name_mentions_airport(&e.name);

    if flags.is_iata && gctx.amr.exact && is_airport {
        2.8
    } else if (same_script && gctx.amr.exact && en == gctx.amr_norm) || rom_exact {
        1.8
    } else if (same_script
        && gctx.amr.exact
        && e.layer == LAYER_STREET
        && strip_directional_affix(en).as_deref() == Some(gctx.amr_norm))
        || rom_street_nodir
    {
        1.65
    } else if flags.is_standalone_bare_place
        && gctx.amr.exact
        && is_macro_admin_layer(e.layer)
        && e.popularity() >= 0.75
    {
        1.8
    } else if gctx.amr.exact
        && ((e.source == SOURCE_CANONICAL
            && matches!(
                e.layer,
                LAYER_LANDMARK | LAYER_CAMPUS | LAYER_LOCALITY | LAYER_MACROHOOD
            )
            && e.popularity() >= 0.70)
            || (gctx.amr.len >= 2
                && matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS | LAYER_LOCALITY)
                && e.popularity() >= 0.75))
    {
        1.7
    } else if same_script
        && gctx.amr.exact
        && e.layer == LAYER_VENUE
        && en.starts_with(gctx.amr_norm)
    {
        let has_local_exact_venue = gctx.has_exact_name_venue
            && gctx.group.iter().any(|o| {
                o.layer == LAYER_VENUE
                    && normalize_attribute(&o.name) == gctx.amr_norm
                    && (haversine_meters(e.lat, e.lon, o.lat, o.lon) <= 1_500.0
                        || (ictx.anchor_rank >= 2
                            && ictx.anchor_center.is_some_and(|(ala, alo)| {
                                haversine_meters(ala, alo, o.lat, o.lon) <= 2_500.0
                            })))
            });
        if has_local_exact_venue && branch_context_hits == 0 {
            if e.name.contains(" - ") || e.name.contains(" – ") {
                0.75
            } else {
                1.05
            }
        } else {
            1.65
        }
    } else if same_script && en == gctx.amr_norm {
        1.1
    } else if same_script && en.starts_with(gctx.amr_norm) {
        0.8
    } else {
        0.0
    }
}

fn compute_intra_group_adjustments(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    gctx: &GroupCtx<'_>,
    e: &TxgEntity,
    en: &str,
    branch_context_hits: usize,
) -> f64 {
    let near_focus = sctx
        .focus_pt
        .is_some_and(|(fla, flo)| haversine_meters(e.lat, e.lon, fla, flo) <= 10_000.0);
    let mut intra_adj = 0.0;
    if branch_context_hits > 0 {
        intra_adj += ((branch_context_hits as f64) * 1.15).min(2.30);
    }
    if gctx.has_any_street_in_interp && matches!(e.layer, LAYER_VENUE | LAYER_LANDMARK) {
        intra_adj -= 3.2;
    }
    if ictx.non_broad_amrs <= 1
        && ictx.unmapped_hns.is_empty()
        && !sctx.is_intersection_query
        && sctx.focus_pt.is_none()
        && sctx.cross_shard_admin_norms.contains(gctx.amr_norm)
        && ((e.layer == LAYER_STREET && !gctx.has_suffix)
            || (e.layer == LAYER_VENUE && matches!(e.source, SOURCE_OVERTURE | 1))
            || (e.layer == LAYER_LANDMARK && e.source == 1 && e.popularity() <= 0.55))
    {
        intra_adj -= 4.5;
    }
    if !sctx.query_mentions_airport
        && !sctx.has_cross_shard_canonical_iata
        && sctx.tokens.len() == 1
        && gctx.amr_norm.ends_with(" airport")
        && e.source != SOURCE_CANONICAL
    {
        intra_adj -= 6.5;
    }
    if ictx.non_broad_amrs <= 1
        && ictx.unmapped_hns.is_empty()
        && !sctx.is_intersection_query
        && !sctx.has_cross_shard_canonical_iata
        && (sctx.focus_pt.is_some()
            || (sctx.tokens.len() == 1
                && !expand_metro_and_territory_code(sctx.tokens[0].as_str()).is_empty()))
        && (sctx.cross_shard_major_macro_norms.contains(gctx.amr_norm)
            || (sctx.tokens.len() == 1
                && sctx.cross_shard_major_macro_norms.contains(sctx.tokens[0].as_str())))
        && ((e.layer == LAYER_VENUE && (en != gctx.amr_norm || e.popularity() < 0.65))
            || (matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS)
                && (en != gctx.amr_norm || !gctx.amr.exact)
                && e.popularity() < 0.78
                && !(sctx.query_mentions_airport && name_mentions_airport(&e.name))))
    {
        intra_adj -= 9.5;
    }
    // Major canonical IATA airport guard: when a 3-letter IATA query resolves a globally notable
    // canonical airport (`pop >= 0.78`, e.g. SFO/LAX/AMS/SIN/SYD), prevent unrelated viewport-local
    // venues, commuter rail stations (e.g. UK rail CRS codes), or non-airport landmarks from
    // outranking the international hub via proximity focus bias.
    if flags.is_iata
        && ictx.non_broad_amrs <= 1
        && ictx.unmapped_hns.is_empty()
        && !sctx.is_intersection_query
        && sctx.focus_pt.is_some()
        && sctx.has_cross_shard_major_iata
        && matches!(e.layer, LAYER_VENUE | LAYER_LANDMARK | LAYER_CAMPUS)
        && !name_mentions_airport(&e.name)
        && e.popularity() < 0.75
    {
        intra_adj -= 7.5;
    }
    if gctx.demote_bare_street
        && e.layer == LAYER_STREET
        && (!near_focus || gctx.has_local_admin_or_place || gctx.has_major_macro_admin)
    {
        intra_adj -= 5.0;
    }
    if ictx.unmapped_hns.is_empty()
        && e.layer == LAYER_STREET
        && en.len() == 2
        && en.bytes().all(|b| b.is_ascii_alphabetic())
    {
        intra_adj -= 4.5;
    }
    let local_lead_venue_vs_remote_admin = gctx.amr.start == 0
        && e.layer == LAYER_VENUE
        && ictx.interp.amr_indices.len() >= 2
        && ictx.anchor_center.is_some_and(|(ala, alo)| {
            haversine_meters(e.lat, e.lon, ala, alo) <= 12_000.0
                && !gctx.group.iter().any(|a| {
                    is_admin_or_subadmin_layer(a.layer)
                        && haversine_meters(a.lat, a.lon, ala, alo) <= 15_000.0
                })
        });
    if gctx.amr_crosses_comma
        && sctx.tokens.len() <= 4
        && e.source != SOURCE_CANONICAL
        && matches!(e.layer, LAYER_LANDMARK | LAYER_VENUE)
    {
        intra_adj -= 3.5;
    }
    if gctx.has_admin_division
        && !is_admin_division_layer(e.layer)
        && !flags.is_iata
        && !local_lead_venue_vs_remote_admin
        && (!near_focus || gctx.has_local_admin_division || gctx.has_major_macro_admin)
        && (e.source == SOURCE_OVERTURE
            || (e.source == 1
                && (gctx.has_exact_name_admin
                    || en != gctx.amr_norm
                    || gctx.group.iter().any(|a| is_macro_admin_layer(a.layer))))
            || (e.source == SOURCE_CANONICAL
                && (gctx.has_exact_name_admin || en != gctx.amr_norm)))
    {
        intra_adj -= if is_poi_layer(e.layer) { 10.0 } else { 5.5 };
    }
    if gctx.has_major_macro_admin
        && matches!(e.layer, LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD)
        && e.popularity() < 0.50
    {
        intra_adj -= 5.5;
    }
    if flags.is_iata && gctx.amr_norm == "airport" && is_admin_or_subadmin_layer(e.layer) {
        intra_adj -= 4.5;
    }
    if flags.is_iata && e.layer == LAYER_CAMPUS {
        if is_airport_ancillary_name(en) {
            intra_adj -= 0.55;
        } else if en.contains("international")
            || en.contains("internacional")
            || en.contains("internazionale")
        {
            intra_adj += 0.35;
        } else if en.contains("airport") {
            intra_adj += 0.15;
        }
    }
    if sctx.query_mentions_airport && e.layer == LAYER_CAMPUS {
        intra_adj += if e.source == SOURCE_CANONICAL { 2.8 } else { 1.8 };
    }
    if e.layer == LAYER_VENUE
        && gctx.amr.len == 1
        && sctx.first_comma_tok >= 2
        && gctx.amr.start > 0
        && gctx.amr.start < sctx.first_comma_tok
    {
        let lead_words_covered = sctx.tokens[..sctx.first_comma_tok]
            .iter()
            .filter(|t| t.chars().count() >= 3 && !is_stopword(t))
            .all(|t| en.split_whitespace().any(|w| w == t.as_str()));
        if !lead_words_covered {
            intra_adj -= 4.2;
        }
    }
    if sctx.tokens.len() >= 3
        && gctx.amr.len == 1
        && is_admin_or_subadmin_layer(e.layer)
        && e.popularity() < 0.65
        && is_short_name_particle(gctx.amr_norm)
    {
        intra_adj -= 4.5;
    }
    if e.source != SOURCE_CANONICAL && is_poi_layer(e.layer) {
        let canon_rad_m =
            if (sctx.query_mentions_airport || flags.is_iata) && e.layer == LAYER_CAMPUS {
                75_000.0
            } else {
                30_000.0
            };
        let has_shard_canon_airport = (sctx.query_mentions_airport || flags.is_iata)
            && matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK)
            && (is_canonical_airport_duplicate(en, e.lat, e.lon, sctx.shard_canonical_airports)
                || (flags.is_iata
                    && name_mentions_airport(&e.name)
                    && sctx.shard_canonical_airports.iter().any(|(_, cla, clo)| {
                        let d = haversine_meters(e.lat, e.lon, *cla, *clo);
                        d > 1_500.0 && d <= 75_000.0
                    })));
        if gctx.has_canonical_landmark || has_shard_canon_airport {
            let has_nearby_landmark = has_shard_canon_airport
                || gctx.group.iter().any(|c| {
                    c.source == SOURCE_CANONICAL
                        && matches!(c.layer, LAYER_CAMPUS | LAYER_LANDMARK)
                        && haversine_meters(e.lat, e.lon, c.lat, c.lon) <= canon_rad_m
                });
            if has_nearby_landmark {
                intra_adj -= 5.6;
            } else if is_commercial_or_overture_poi(e) {
                intra_adj -= 2.5;
            }
        } else if is_commercial_or_overture_poi(e)
            && e.layer == LAYER_VENUE
            && gctx.group.iter().any(|c| {
                matches!(c.layer, LAYER_CAMPUS | LAYER_LANDMARK)
                    && haversine_meters(e.lat, e.lon, c.lat, c.lon) <= 30_000.0
            })
        {
            intra_adj -= 3.5;
        } else if is_commercial_or_overture_poi(e)
            && gctx.has_canonical_venue
            && e.layer == LAYER_VENUE
            && gctx.group.iter().any(|c| {
                c.source != SOURCE_OVERTURE
                    && c.layer == LAYER_VENUE
                    && haversine_meters(e.lat, e.lon, c.lat, c.lon) <= 500.0
            })
        {
            intra_adj -= 2.5;
        }
    }
    if is_commercial_or_overture_poi(e)
        && matches!(e.layer, LAYER_LANDMARK | LAYER_VENUE)
        && e.name.contains(',')
    {
        let etoks: Vec<&str> = en.split_whitespace().collect();
        if (2..=4).contains(&etoks.len()) {
            let last = etoks[etoks.len() - 1];
            if last.len() == 2
                && last.bytes().all(|b| b.is_ascii_alphabetic())
                && !is_bare_street_affix(last)
            {
                intra_adj -= 5.5;
            }
        }
    }
    intra_adj
}

fn compute_layer_and_anchor_score(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    gctx: &GroupCtx<'_>,
    e: &TxgEntity,
    is_multiword_standalone_poi: bool,
) -> (f64, f64) {
    let fine_pc_boost =
        if e.layer == LAYER_POSTALCODE && ictx.unmapped_hns.is_empty() && gctx.is_fine_pc_amr {
            2.2
        } else {
            0.0
        };
    let (pc_country_p, pc_reg_p, pc_metro_p) = if e.layer == LAYER_POSTALCODE {
        compute_postcode_prominence(sctx, e, flags.is_standalone_bare_place)
    } else {
        (0.0, 0.0, 0.0)
    };

    if flags.is_standalone_bare_place && !is_multiword_standalone_poi {
        let lp = match e.layer {
            l if is_macro_admin_layer(l) => 2.5 + e.popularity() * 3.8,
            LAYER_POSTALCODE => {
                let fmt_adj = if sctx.trimmed.contains(' ') == e.name.contains(' ') {
                    0.35
                } else {
                    -0.45
                };
                -1.45
                    + fine_pc_boost
                    + fmt_adj
                    + e.popularity() * 2.85
                    + pc_metro_p * 1.95
                    + pc_country_p * 1.45
                    + pc_reg_p * 0.45
            }
            LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD => 2.1 + e.popularity() * 2.0,
            l if is_poi_layer(l) => 1.7 + e.popularity() * 2.4,
            LAYER_STREET => 1.0 + e.popularity() * 0.8,
            _ => (layer_specificity_rank(e.layer) as f64) * 0.35 + e.popularity() * 1.1,
        };
        let ab = if is_container_layer(e.layer) {
            0.0
        } else {
            anchor_proximity_bonus(ictx.anchor_center, e.lat, e.lon, 1.4, 3.0)
        };
        return (lp, ab);
    }

    let pc_prom_adj = if e.layer == LAYER_POSTALCODE
        && ictx.unmapped_hns.is_empty()
        && (!gctx.interp_has_locality || e.popularity() < 0.20)
    {
        let prom =
            0.40 * e.popularity() + 0.30 * pc_metro_p + 0.20 * pc_country_p + 0.10 * pc_reg_p;
        let typo_pen = if e.popularity() < 0.20 { -2.5 } else { 0.0 };
        ((prom - 0.72) * 2.5).min(0.0) + typo_pen
    } else {
        0.0
    };
    let lead_poi_adj = if flags.has_lead_exact_poi {
        if gctx.amr.start == 0 && is_poi_layer(e.layer) {
            1.4
        } else if gctx.amr.start > 0
            && matches!(
                e.layer,
                LAYER_MACROHOOD
                    | LAYER_NEIGHBOURHOOD
                    | LAYER_MICROHOOD
                    | LAYER_STREET
                    | LAYER_VENUE
                    | LAYER_LANDMARK
            )
        {
            -1.6
        } else {
            0.0
        }
    } else {
        0.0
    };
    let pop_w = if flags.pure_admin_multi && e.layer == LAYER_LOCALITY {
        2.5
    } else {
        1.1
    };
    let rural_pc_adj = if e.layer == LAYER_POSTALCODE {
        gctx.rural_pc_vs_loc_pen
    } else {
        0.0
    };
    let spec_score = layer_specificity_weight(e.layer) * 5.2
        + fine_pc_boost
        + e.popularity() * pop_w
        + pc_prom_adj
        + rural_pc_adj
        + lead_poi_adj;
    let prox = if is_container_layer(e.layer)
        && !(e.layer == LAYER_POSTALCODE && gctx.is_fine_pc_amr)
    {
        0.0
    } else if e.layer == LAYER_VENUE {
        if ictx.anchor_rank >= 2 {
            let b = anchor_proximity_bonus(ictx.anchor_center, e.lat, e.lon, 2.6, 2.0);
            let far_pen = ictx
                .anchor_center
                .map(|(ala, alo)| {
                    let d = haversine_meters(ala, alo, e.lat, e.lon);
                    if d > 20_000.0 {
                        -2.6
                    } else if d > 10_000.0 {
                        -1.6
                    } else {
                        0.0
                    }
                })
                .unwrap_or(0.0);
            b + far_pen
        } else {
            anchor_proximity_bonus(ictx.anchor_center, e.lat, e.lon, 0.85, 5.0)
        }
    } else if matches!(e.layer, LAYER_LANDMARK | LAYER_CAMPUS) && ictx.anchor_rank <= 1 {
        let base_p = anchor_proximity_bonus(ictx.anchor_center, e.lat, e.lon, 0.15, 20.0);
        if e.layer == LAYER_LANDMARK && e.source != SOURCE_CANONICAL {
            let d_m = ictx
                .anchor_center
                .map(|(ala, alo)| haversine_meters(ala, alo, e.lat, e.lon))
                .unwrap_or(0.0);
            base_p
                + if d_m > 8_000.0 {
                    -1.2
                } else if d_m > 5_000.0 {
                    -0.5
                } else {
                    0.0
                }
        } else {
            base_p
        }
    } else {
        anchor_proximity_bonus(ictx.anchor_center, e.lat, e.lon, 1.1, 8.0)
    };
    (spec_score, prox)
}

fn score_amr_entity_group<'a>(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    amr_idx: usize,
    group: &[&'a TxgEntity],
    interp_conflicting: &[String],
) -> Vec<(&'a TxgEntity, f64)> {
    let amr = &sctx.amrs[amr_idx];
    let amr_norm = amr.row.norm.as_str();
    let has_suffix = attr_has_street_suffix(amr_norm);
    let has_admin_or_place = group.iter().any(|e| {
        is_admin_or_subadmin_layer(e.layer)
            || matches!(e.layer, LAYER_POSTALCODE | LAYER_CAMPUS | LAYER_LANDMARK)
    });
    let interp_has_locality = ictx
        .all_matched_ents
        .iter()
        .any(|c| c.layer == LAYER_LOCALITY);

    let max_loc_amr_area = ictx
        .interp
        .amr_indices
        .iter()
        .zip(ictx.entities_per_amr.iter())
        .filter(|&(&oi, ogrp)| oi != amr_idx && ogrp.iter().any(|e| e.layer == LAYER_LOCALITY))
        .map(|(&oi, _)| sctx.amrs[oi].row.footprint.area_steradians())
        .fold(0.0f64, f64::max);
    let other_amr_words: Vec<String> = ictx
        .interp
        .amr_indices
        .iter()
        .zip(ictx.entities_per_amr.iter())
        .filter(|&(&oi, ogrp)| {
            if oi == amr_idx
                || ogrp
                    .iter()
                    .any(|e| matches!(e.layer, LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY))
            {
                return false;
            }
            let has_sub = ogrp.iter().any(|e| {
                matches!(
                    e.layer,
                    LAYER_MACROHOOD
                        | LAYER_NEIGHBOURHOOD
                        | LAYER_MICROHOOD
                        | LAYER_CAMPUS
                        | LAYER_LANDMARK
                        | LAYER_STREET
                )
            });
            let has_loc = ogrp.iter().any(|e| e.layer == LAYER_LOCALITY);
            let is_narrow_subcity = has_loc
                && max_loc_amr_area > 0.0
                && sctx.amrs[oi].row.footprint.area_steradians() < max_loc_amr_area * 0.5;
            (has_sub
                && (!has_loc
                    || is_narrow_subcity
                    || ogrp.iter().any(|e| {
                        matches!(
                            e.layer,
                            LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD
                        )
                    })))
                || is_narrow_subcity
        })
        .flat_map(|(&oi, _)| {
            sctx.amrs[oi]
                .row
                .norm
                .split_whitespace()
                .filter(|w| w.len() >= 3 && !is_stopword(w))
                .map(str::to_string)
        })
        .collect();

    let min_other_loc_area = if interp_has_locality {
        ictx.interp
            .amr_indices
            .iter()
            .zip(ictx.entities_per_amr.iter())
            .filter(|&(&oi, ogrp)| oi != amr_idx && ogrp.iter().any(|c| c.layer == LAYER_LOCALITY))
            .map(|(&oi, _)| sctx.amrs[oi].row.footprint.area_steradians())
            .filter(|&a| a > 0.0)
            .fold(f64::INFINITY, f64::min)
    } else {
        f64::INFINITY
    };
    let is_fine_pc_amr = is_fine_unit_postcode(amr_norm);
    let gctx = GroupCtx {
        amr,
        amr_norm,
        group,
        amr_rarity: amr.row.idf(),
        has_suffix,
        has_admin_division: group.iter().any(|e| is_admin_or_subadmin_layer(e.layer)),
        has_exact_name_admin: group
            .iter()
            .any(|e| is_admin_or_subadmin_layer(e.layer) && normalize_attribute(&e.name) == amr_norm),
        has_major_macro_admin: group.iter().any(|e| {
            is_macro_admin_layer(e.layer)
                && e.popularity() >= 0.75
                && normalize_attribute(&e.name) == amr_norm
        }),
        has_canonical_landmark: group
            .iter()
            .any(|e| e.source == SOURCE_CANONICAL && matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK)),
        has_canonical_venue: group
            .iter()
            .any(|e| e.source != SOURCE_OVERTURE && e.layer == LAYER_VENUE),
        demote_bare_street: ictx.unmapped_hns.is_empty() && !has_suffix && has_admin_or_place,
        has_local_admin_or_place: sctx.focus_pt.is_some_and(|(fla, flo)| {
            group.iter().any(|e| {
                (is_admin_division_layer(e.layer)
                    || matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK))
                    && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
            })
        }),
        has_local_admin_division: sctx.focus_pt.is_some_and(|(fla, flo)| {
            group.iter().any(|e| {
                matches!(e.layer, LAYER_COUNTRY..=LAYER_MICROHOOD)
                    && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
            })
        }),
        has_exact_name_venue: group
            .iter()
            .any(|e| e.layer == LAYER_VENUE && normalize_attribute(&e.name) == amr_norm),
        has_any_street_in_interp: sctx.is_intersection_query
            && (sctx.tokens.iter().any(|t| is_bare_street_affix(t))
                || ictx
                    .entities_per_amr
                    .iter()
                    .filter(|g| g.iter().any(|e| e.layer == LAYER_STREET))
                    .count()
                    >= 2)
            && ictx.all_matched_ents.iter().any(|e| e.layer == LAYER_STREET),
        amr_crosses_comma: span_crosses_clause_break(amr.start, amr.len, sctx.clause_break_mask),
        interp_has_locality,
        is_fine_pc_amr,
        rural_pc_vs_loc_pen: if interp_has_locality
            && !is_fine_pc_amr
            && amr.row.footprint.area_steradians() >= 3.0e-6
            && min_other_loc_area < amr.row.footprint.area_steradians() * 0.65
        {
            -1.2
        } else {
            0.0
        },
    };

    let mut grp_scored: Vec<(&TxgEntity, f64)> = Vec::with_capacity(group.len());
    for &e in group {
        let en = normalize_attribute(&e.name);
        let branch_context_hits = if e.layer == LAYER_VENUE && !other_amr_words.is_empty() {
            let en_words: Vec<&str> = en.split_whitespace().collect();
            other_amr_words
                .iter()
                .filter(|w| {
                    en_words.contains(&w.as_str())
                        && !amr_norm.split_whitespace().any(|aw| aw == w.as_str())
                })
                .count()
        } else {
            0
        };
        let exact_name =
            compute_exact_name_score(ictx, flags, &gctx, e, &en, branch_context_hits);
        let intra_adj = compute_intra_group_adjustments(
            sctx,
            ictx,
            flags,
            &gctx,
            e,
            &en,
            branch_context_hits,
        );
        let is_multiword_standalone_poi = flags.is_standalone_bare_place
            && !gctx.has_admin_division
            && !sctx.cross_shard_macro_admin_norms.contains(amr_norm)
            && e.source == SOURCE_CANONICAL
            && ((amr.len >= 2 && is_poi_layer(e.layer))
                || (e.layer == LAYER_CAMPUS && sctx.tokens.len() >= 2));
        let (layer_and_pop, anchor_b) = compute_layer_and_anchor_score(
            sctx,
            ictx,
            flags,
            &gctx,
            e,
            is_multiword_standalone_poi,
        );
        let rarity_b = if flags.is_standalone_bare_place && !is_multiword_standalone_poi {
            0.8
        } else if flags.pure_admin_multi && e.layer == LAYER_LOCALITY {
            (gctx.amr_rarity / 12.0).min(0.65)
        } else {
            (gctx.amr_rarity / 8.0).min(1.6)
        };
        let uncovered_word_b = if !is_container_layer(e.layer) && !interp_conflicting.is_empty() {
            let pwords: Vec<&str> = en.split_whitespace().collect();
            let m = interp_conflicting
                .iter()
                .filter(|ct| pwords.contains(&ct.as_str()))
                .count();
            ((m as f64) * 0.55).min(1.10)
        } else {
            0.0
        };
        let s = layer_and_pop
            + exact_name
            + rarity_b
            + (amr.len as f64).min(4.0) * 0.35
            + anchor_b
            + focus_proximity_bias(sctx.focus_pt, e.lat, e.lon) * 1.4
            + intra_adj
            + uncovered_word_b;
        grp_scored.push((e, s));
    }
    grp_scored.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.hilbert_id.cmp(&b.0.hilbert_id))
    });
    grp_scored
}

fn compute_postcode_prominence(
    sctx: &ShardScoreCtx<'_>,
    e: &TxgEntity,
    is_standalone_bare_place: bool,
) -> (f64, f64, f64) {
    let get_p = |idx: u32| -> f64 {
        (idx != NO_ADMIN)
            .then(|| sctx.macros.get(idx as usize).map(|a| a.popularity()))
            .flatten()
            .unwrap_or(0.0)
    };
    let loc_p = get_p(e.parent_admins[3]);
    let county_p = get_p(e.parent_admins[2]);
    let mut ctry_p = get_p(e.parent_admins[0]);
    if ctry_p == 0.0 {
        ctry_p = sctx
            .macros
            .iter()
            .filter(|a| a.layer == LAYER_COUNTRY)
            .map(|a| a.popularity())
            .fold(0.0f64, f64::max);
    }
    let mut reg_p = get_p(e.parent_admins[1]);
    if reg_p == 0.0 {
        reg_p = sctx
            .macros
            .iter()
            .filter(|a| a.layer == LAYER_REGION)
            .map(|a| a.popularity())
            .fold(0.0f64, f64::max)
            * 0.85;
    }
    let near_boot_p = sctx
        .boot_admins
        .iter()
        .filter(|m| {
            m.layer == LAYER_LOCALITY
                && (m.lat - e.lat).abs() <= 0.14
                && (m.lon - e.lon).abs() <= 0.22
        })
        .map(|m| {
            let d_km = haversine_meters(m.lat, m.lon, e.lat, e.lon) / 1000.0;
            if d_km <= 14.0 {
                ((m.pop_q8 as f64) / 255.0) / (1.0 + d_km / 8.0)
            } else {
                0.0
            }
        })
        .fold(0.0f64, f64::max);
    let router_pc_p = if is_standalone_bare_place && sctx.shard_postal_prom > 0 {
        (sctx.shard_postal_prom as f64) / 255.0
    } else {
        0.0
    };
    (
        ctry_p,
        reg_p,
        loc_p.max(county_p * 0.80).max(near_boot_p).max(router_pc_p),
    )
}

fn rank_amr_groups<'a>(
    flags: &PlaceFlags,
    per_amr_scored: Vec<AmrScoredGroup<'a>>,
) -> Vec<(&'a TxgEntity, usize, f64, bool)> {
    let multi_container = !flags.is_standalone_bare_place
        && per_amr_scored.len() >= 2
        && per_amr_scored.iter().all(|(_, _, g)| {
            g.first()
                .is_some_and(|(e, _)| is_macro_admin_layer(e.layer) || e.layer == LAYER_POSTALCODE)
        });
    let min_loc_area = per_amr_scored
        .iter()
        .filter_map(|(_, area_sr, g)| {
            g.first()
                .filter(|(e, _)| e.layer == LAYER_LOCALITY)
                .map(|_| *area_sr)
        })
        .fold(f64::INFINITY, f64::min);
    let max_loc_area = per_amr_scored
        .iter()
        .filter_map(|(_, area_sr, g)| {
            g.first()
                .filter(|(e, _)| e.layer == LAYER_LOCALITY)
                .map(|_| *area_sr)
        })
        .fold(0.0f64, f64::max);

    let mut scored_ents: Vec<(&TxgEntity, usize, f64, bool)> = Vec::new();
    for (amr_idx, area_sr, grp) in per_amr_scored {
        let is_rural_broader_pc = grp
            .first()
            .is_some_and(|(e, _)| e.layer == LAYER_POSTALCODE)
            && min_loc_area.is_finite()
            && area_sr > min_loc_area * 1.5;
        let area_adj = if multi_container {
            if flags.pure_admin_multi {
                if grp.first().is_some_and(|(e, _)| e.layer == LAYER_LOCALITY) {
                    1.4
                } else {
                    0.0
                }
            } else {
                match grp.first().map(|(e, _)| e.layer) {
                    Some(LAYER_POSTALCODE) => {
                        if is_rural_broader_pc { 0.4 } else { 1.8 }
                    }
                    Some(LAYER_LOCALITY) => {
                        if min_loc_area.is_finite()
                            && max_loc_area > min_loc_area * 2.5
                            && area_sr <= min_loc_area * 1.35
                        {
                            2.4
                        } else {
                            1.4
                        }
                    }
                    Some(LAYER_COUNTY) => 0.7,
                    Some(LAYER_REGION) => 0.3,
                    _ => 0.0,
                }
            }
        } else {
            0.0
        };
        for (e, s) in grp.into_iter().take(6) {
            scored_ents.push((e, amr_idx, s + area_adj, is_rural_broader_pc));
        }
    }
    scored_ents.sort_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| a.0.hilbert_id.cmp(&b.0.hilbert_id))
    });
    scored_ents.truncate(8);
    scored_ents
}

fn resolve_street_entity_point(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    primary: &TxgEntity,
    interp_conflicting: &[String],
) -> (f64, f64) {
    let eff_street_anchor = if ictx.anchor_rank > 0 {
        ictx.anchor_center
    } else {
        sctx.focus_pt
    };
    let pnorm = normalize_attribute(&primary.name);
    let mut sibling_segs: Vec<&TxgEntity> = Vec::new();
    let mut st_addrs: Vec<&TxgAddr> = Vec::new();
    for &e in ictx.all_matched_ents {
        if e.layer == LAYER_STREET
            && normalize_attribute(&e.name) == pnorm
            && (ictx.anchor_rank > 0
                || haversine_meters(primary.lat, primary.lon, e.lat, e.lon) <= 5_000.0)
        {
            sibling_segs.push(e);
            if let Some(rows) = sctx.addr_by_street.get(&(sctx.si, e.hilbert_id)) {
                st_addrs.extend(rows.iter());
            }
        }
    }
    if sibling_segs.is_empty() {
        sibling_segs.push(primary);
    }
    let poi_snapped = if !sctx.focus_pois.is_empty() && !interp_conflicting.is_empty() {
        snap_street_to_colocated_poi(
            sctx,
            &sibling_segs,
            interp_conflicting,
            !sctx.query_postcodes.is_empty(),
            eff_street_anchor,
            None,
        )
    } else {
        None
    };
    let pc_snapped = if poi_snapped.is_none() && !sctx.query_postcodes.is_empty() {
        snap_addrs_to_postcode(&st_addrs, sctx.query_postcodes)
    } else {
        None
    };
    poi_snapped
        .or(pc_snapped)
        .unwrap_or_else(|| snap_street_to_anchor(&sibling_segs, eff_street_anchor, ictx.fine_unit_center))
}

fn compute_cross_comma_thematic_pen(
    sctx: &ShardScoreCtx<'_>,
    primary: &TxgEntity,
    primary_amr: &super::house::MatchedAmr,
    comps: &TxgComponents,
) -> f64 {
    let Some(bi) = (primary_amr.start..primary_amr.start + primary_amr.len - 1)
        .find(|&i| i < 64 && (sctx.clause_break_mask & (1u64 << i)) != 0)
    else {
        return 0.0;
    };
    let post_toks: Vec<&str> = sctx.tokens[bi + 1..primary_amr.start + primary_amr.len]
        .iter()
        .map(String::as_str)
        .filter(|t| t.chars().count() >= 3 && !is_stopword(t))
        .collect();
    if post_toks.is_empty() {
        return 0.0;
    }
    let p_subloc = sublocality_name(sctx.macros, primary).map(normalize_attribute);
    let admin_vals: Vec<String> = [
        comps.locality.as_deref().map(normalize_attribute),
        comps.county.as_deref().map(normalize_attribute),
        comps.region.as_deref().map(normalize_attribute),
        comps.neighbourhood.as_deref().map(normalize_attribute),
        p_subloc,
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    let agrees_post = post_toks
        .iter()
        .any(|&pt| admin_vals.iter().any(|av| av.split_whitespace().any(|w| w == pt)));
    if !agrees_post { -4.5 } else { 0.0 }
}

struct PlaceCandMetrics<'a> {
    primary: &'a TxgEntity,
    primary_norm: &'a str,
    lat: f64,
    lon: f64,
    admin_agree: f64,
    has_matched_local_admin: bool,
    local_admin_agree: bool,
    query_has_street_hint: bool,
    conflicting_len: usize,
}

fn compute_place_anchor_bonus(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    cand: &PlaceCandMetrics<'_>,
) -> f64 {
    let PlaceCandMetrics {
        primary,
        lat,
        lon,
        admin_agree,
        has_matched_local_admin,
        local_admin_agree,
        conflicting_len,
        ..
    } = *cand;
    let has_conflicting = conflicting_len > 0;
    if flags.is_standalone_bare_place || is_macro_admin_layer(primary.layer) {
        return 0.0;
    }
    let d_anchor = ictx
        .anchor_center
        .map(|(ala, alo)| haversine_meters(ala, alo, lat, lon))
        .unwrap_or(0.0);
    if primary.layer == LAYER_VENUE {
        if !ictx.unmapped_hns.is_empty() && matches!(primary.source, SOURCE_OVERTURE | 1) {
            return 0.0;
        }
        let base = if ictx.anchor_rank >= 2 {
            anchor_proximity_bonus(ictx.anchor_center, lat, lon, 2.4, 2.0)
        } else {
            anchor_proximity_bonus(ictx.anchor_center, lat, lon, 0.85, 5.0)
        };
        if ((ictx.anchor_rank >= 2 || (has_matched_local_admin && !local_admin_agree))
            && d_anchor > 20_000.0)
            || (has_matched_local_admin && has_conflicting && d_anchor > 25_000.0)
        {
            base - 3.6
        } else if (ictx.anchor_rank >= 2 || (has_matched_local_admin && !local_admin_agree))
            && d_anchor > 10_000.0
        {
            base - 2.2
        } else if admin_agree == 0.0 && d_anchor > 15_000.0 {
            base - 1.8
        } else {
            base
        }
    } else if matches!(primary.layer, LAYER_LANDMARK | LAYER_CAMPUS) {
        let base = if ictx.anchor_rank <= 1 {
            let base_p = anchor_proximity_bonus(ictx.anchor_center, lat, lon, 0.15, 20.0);
            if primary.layer == LAYER_LANDMARK && primary.source != SOURCE_CANONICAL {
                base_p
                    + if d_anchor > 8_000.0 {
                        -1.2
                    } else if d_anchor > 5_000.0 {
                        -0.5
                    } else {
                        0.0
                    }
            } else {
                base_p
            }
        } else {
            anchor_proximity_bonus(ictx.anchor_center, lat, lon, 0.9, 12.0)
        };
        if primary.layer == LAYER_LANDMARK
            && has_matched_local_admin
            && (d_anchor > 50_000.0
                || (!local_admin_agree && d_anchor > 40_000.0)
                || (has_conflicting && d_anchor > 25_000.0))
        {
            base - 2.2
        } else {
            base
        }
    } else if primary.layer == LAYER_STREET {
        let base = anchor_proximity_bonus(ictx.anchor_center, lat, lon, 0.9, 12.0);
        if has_matched_local_admin && sctx.query_postcodes.is_empty() {
            if d_anchor > 25_000.0 {
                base - 1.5
            } else if d_anchor > 18_000.0 {
                base - 0.8
            } else {
                base
            }
        } else {
            base
        }
    } else {
        anchor_proximity_bonus(ictx.anchor_center, lat, lon, 0.9, 12.0)
    }
}

fn lookup_macro_poly_bounds(
    sctx: &ShardScoreCtx<'_>,
    primary: &TxgEntity,
    primary_norm: &str,
) -> (Option<[f64; 4]>, Option<serde_json::Value>) {
    if (primary.layer as usize) >= 4 {
        return find_admin_bounds(sctx.macros, sctx.locals, primary);
    }
    let pidx = primary.parent_admins[primary.layer as usize];
    if pidx != NO_ADMIN {
        if let Some(ma) = sctx.macro_poly_by_idx.get(&(sctx.si, pidx)) {
            if ma.layer == primary.layer && normalize_attribute(&ma.name) == primary_norm {
                if let Some(ref g) = ma.geometry {
                    let bb = admin_geom_bbox(g);
                    let gj = geometry_to_compact_geojson(g, 16);
                    if bb.is_some() || gj.is_some() {
                        return (bb, gj);
                    }
                }
            }
        }
    }
    let mut best: Option<(f64, Option<[f64; 4]>, Option<serde_json::Value>)> = None;
    for (&(msi, _), ma) in sctx.macro_poly_by_idx {
        if msi != sctx.si || ma.layer != primary.layer {
            continue;
        }
        let Some(ref g) = ma.geometry else {
            continue;
        };
        if normalize_attribute(&ma.name) != primary_norm {
            continue;
        }
        let bb = admin_geom_bbox(g);
        let gj = geometry_to_compact_geojson(g, 16);
        if bb.is_none() && gj.is_none() {
            continue;
        }
        let d = haversine_meters(primary.lat, primary.lon, ma.lat, ma.lon);
        if best.as_ref().is_none_or(|b| d < b.0) {
            best = Some((d, bb, gj));
        }
    }
    best.map(|(_, bb, gj)| (bb, gj))
        .unwrap_or_else(|| find_admin_bounds(sctx.macros, sctx.locals, primary))
}

fn compute_place_entity_prior(
    ictx: &InterpScoreCtx<'_>,
    cand: &PlaceCandMetrics<'_>,
    ent_bonus: f64,
    name_uncovered_bonus: f64,
    ent_anchor_bonus: f64,
    is_rural_broader_pc: bool,
) -> f64 {
    let PlaceCandMetrics {
        primary,
        primary_norm,
        admin_agree,
        query_has_street_hint,
        conflicting_len,
        ..
    } = *cand;
    let raw = ent_bonus * 0.45 + name_uncovered_bonus;
    if ictx.unmapped_hns.is_empty()
        || !(is_container_layer(primary.layer)
            || matches!(
                primary.layer,
                LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD | LAYER_STREET | LAYER_LANDMARK | LAYER_VENUE
            ))
    {
        return raw;
    }
    if primary.layer == LAYER_LANDMARK
        && !query_has_street_hint
        && (admin_agree > 0.0 || ent_anchor_bonus > 0.25)
        && conflicting_len < 6
    {
        return raw;
    }
    let cap = match primary.layer {
        LAYER_STREET => {
            if admin_agree > 0.0 { 2.4 } else { 1.6 }
        }
        LAYER_LANDMARK => {
            if conflicting_len >= 6 {
                1.1
            } else if admin_agree > 0.0 || ent_anchor_bonus > 0.25 {
                2.4
            } else if conflicting_len >= 3 {
                0.85
            } else {
                1.2
            }
        }
        LAYER_NEIGHBOURHOOD | LAYER_MICROHOOD => {
            if admin_agree > 0.0 && conflicting_len < 6 {
                1.35
            } else {
                0.90
            }
        }
        LAYER_VENUE => {
            if admin_agree > 0.0 || ent_anchor_bonus > 0.25 {
                2.0
            } else {
                1.2
            }
        }
        LAYER_POSTALCODE => {
            if is_fine_unit_postcode(primary_norm) {
                1.85
            } else if ictx.verified_amrs_cnt == 1 && admin_agree == 0.0 && conflicting_len >= 5 {
                0.35
            } else if !is_rural_broader_pc && (ictx.verified_amrs_cnt >= 2 || admin_agree > 0.0) {
                1.70
            } else {
                1.15
            }
        }
        LAYER_LOCALITY => 1.40,
        _ => 1.50,
    };
    let uncorr_pc_pen = if primary.layer == LAYER_POSTALCODE
        && ictx.verified_amrs_cnt == 1
        && admin_agree == 0.0
        && conflicting_len >= 6
    {
        1.0
    } else {
        0.0
    };
    raw.min(cap) - uncorr_pc_pen
}

fn apply_ungrounded_confidence_caps(
    sctx: &ShardScoreCtx<'_>,
    ictx: &InterpScoreCtx<'_>,
    flags: &PlaceFlags,
    cand: &PlaceCandMetrics<'_>,
    confidence: &mut f64,
) {
    let PlaceCandMetrics {
        primary,
        primary_norm,
        admin_agree,
        query_has_street_hint,
        conflicting_len,
        ..
    } = *cand;
    let has_conflicting = conflicting_len > 0;
    if !ictx.unmapped_hns.is_empty()
        && matches!(primary.layer, LAYER_VENUE | LAYER_LANDMARK)
        && has_conflicting
        && query_has_street_hint
    {
        *confidence = confidence.min(0.62);
    }
    if flags.is_standalone_bare_place
        && primary.layer == LAYER_STREET
        && sctx.tokens.len() >= 2
        && !sctx.trimmed.contains(',')
        && sctx.focus_pt.is_none()
        && !attr_has_street_suffix(&sctx.amrs[ictx.interp.amr_indices[0]].row.norm)
        && !sctx.tokens.iter().any(|t| is_bare_street_affix(t))
    {
        *confidence = confidence.min(0.58);
    }
    if (primary.source == SOURCE_OVERTURE || primary.source == 1)
        && matches!(primary.layer, LAYER_VENUE | LAYER_LANDMARK)
        && ictx.interp.amr_indices.len() == 1
        && sctx.focus_pt.is_none()
        && admin_agree == 0.0
        && primary.popularity() <= 0.58
    {
        *confidence = confidence.min(0.58);
    }
    if sctx.tokens.len() == 2
        && !sctx.trimmed.contains(',')
        && ictx.unmapped_hns.is_empty()
        && sctx.focus_pt.is_none()
        && matches!(primary.layer, LAYER_LANDMARK | LAYER_VENUE)
        && ictx
            .interp
            .amr_indices
            .iter()
            .all(|&ai| sctx.amrs[ai].len == 1)
    {
        let exact_1tok = ictx
            .interp
            .amr_indices
            .iter()
            .any(|&ai| sctx.amrs[ai].row.norm == primary_norm);
        let starts_digit = primary
            .name
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit());
        if !exact_1tok && (starts_digit || primary_norm.split_whitespace().count() >= 3) {
            *confidence = confidence.min(0.55);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::types::TxgComponents;

    fn make_hit(
        name: &str,
        layer: &str,
        lat: f64,
        lon: f64,
        score: f64,
        confidence: f64,
    ) -> TxgHit {
        TxgHit {
            name: name.to_string(),
            label: name.to_string(),
            layer: layer.to_string(),
            lat,
            lon,
            score,
            confidence,
            shard_id: "eu_0".to_string(),
            ..TxgHit::default()
        }
    }

    #[test]
    fn intra_shard_grounding_derives_countries_from_data_and_penalizes_local_conflicts() {
        // Empty input and ungrounded hits must be a no-op.
        let mut empty: Vec<TxgHit> = Vec::new();
        apply_txg_intra_shard_grounding_guard(&mut empty, &HashMap::new());
        assert!(empty.is_empty());

        // Broad countries derive from `LAYER_COUNTRY` archive topology (no hardcoded list).
        let mut known_countries: HashMap<String, (bool, Vec<String>)> = HashMap::new();
        known_countries.insert("polska".into(), (true, vec!["poland".into()]));
        known_countries.insert("brasil".into(), (true, vec!["brazil".into()]));
        known_countries.insert("france".into(), (true, vec!["france".into()]));

        // A locality hit mentioning country tokens ("polska", "brasil", "uk", "france")
        // must NOT ground those country tokens as local anchors that penalize a distant city.
        let mut anchor_loc = make_hit("Krakow", "locality", 50.0647, 19.9450, 8.0, 0.9);
        anchor_loc.matched_tokens = vec![
            "krakow".into(),
            "polska".into(),
            "brasil".into(),
            "uk".into(),
            "france".into(),
        ];
        anchor_loc.components = Some(TxgComponents {
            country: Some("France".into()),
            ..TxgComponents::default()
        });

        // Hit 300 km away that conflicts only on country tokens -> must NOT receive local penalty.
        let mut far_country_only = make_hit("Gdansk", "locality", 54.3520, 18.6466, 7.0, 0.85);
        far_country_only.matched_tokens = vec!["gdansk".into()];
        far_country_only.conflicting_tokens =
            vec!["polska".into(), "brasil".into(), "uk".into(), "france".into()];

        // Hit 300 km away that conflicts on local anchor "krakow" -> MUST be heavily penalized.
        let mut far_local_conflict = make_hit("Warsaw", "locality", 52.2297, 21.0122, 7.0, 0.85);
        far_local_conflict.matched_tokens = vec!["warsaw".into()];
        far_local_conflict.conflicting_tokens = vec!["krakow".into()];

        // Direct/overlay hits are exempt even when conflicting with grounded local anchors.
        let mut direct_hit = make_hit("Direct", "locality", 52.2297, 21.0122, 12.0, 0.99);
        direct_hit.shard_id = "direct".to_string();
        direct_hit.conflicting_tokens = vec!["krakow".into()];

        let mut results = vec![anchor_loc, far_country_only, far_local_conflict, direct_hit];
        apply_txg_intra_shard_grounding_guard(&mut results, &known_countries);

        assert!((results[1].score - 7.0).abs() < 1e-9, "country tokens must not ground locally");
        assert!((results[1].confidence - 0.85).abs() < 1e-9);
        assert!(
            results[2].score < 0.0 && results[2].confidence < 0.45,
            "distant local anchor conflict must be penalized: score={}, conf={}",
            results[2].score,
            results[2].confidence
        );
        assert!((results[3].score - 12.0).abs() < 1e-9, "direct hits must be exempt");
    }

    #[test]
    fn intra_shard_grounding_penalizes_contradicting_country_component() {
        let mut country_hit = make_hit("Canada", "country", 56.13, -106.34, 8.0, 0.9);
        country_hit.matched_tokens = vec!["canada".into()];

        let mut wrong_country = make_hit("London", "locality", 37.13, -84.08, 9.0, 0.9);
        wrong_country.matched_tokens = vec!["london".into()];
        wrong_country.conflicting_tokens = vec!["canada".into()];
        wrong_country.components = Some(TxgComponents {
            country: Some("United States".into()),
            ..TxgComponents::default()
        });

        let mut right_country = make_hit("London", "locality", 42.98, -81.24, 9.0, 0.9);
        right_country.matched_tokens = vec!["london".into()];
        right_country.conflicting_tokens = vec!["canada".into()];
        right_country.components = Some(TxgComponents {
            country: Some("Canada".into()),
            ..TxgComponents::default()
        });

        let mut results = vec![country_hit, wrong_country, right_country];
        apply_txg_intra_shard_grounding_guard(&mut results, &HashMap::new());

        assert!((results[1].score - 2.5).abs() < 1e-9, "mismatched country gets -6.5 penalty");
        assert!((results[1].confidence - 0.9 * 0.45).abs() < 1e-9);
        assert!((results[2].score - 9.0).abs() < 1e-9, "matching country is unpenalized");

        // Even WITHOUT a standalone `country` hit, an address hit matching a broad country AMR
        // grounds country-contradiction checks against wrong-country hits.
        let mut known_jp: HashMap<String, (bool, Vec<String>)> = HashMap::new();
        known_jp.insert("japan".into(), (true, vec!["japan".into()]));
        let mut jp_addr = make_hit("Ginza 1", "address", 35.67, 139.76, 8.5, 0.9);
        jp_addr.matched_tokens = vec!["ginza".into(), "japan".into()];
        jp_addr.components = Some(TxgComponents {
            country: Some("Japan".into()),
            ..TxgComponents::default()
        });
        let mut wrong_us = make_hit("Ginza Rd", "address", 37.77, -122.42, 9.0, 0.9);
        wrong_us.matched_tokens = vec!["ginza".into()];
        wrong_us.conflicting_tokens = vec!["japan".into()];
        wrong_us.components = Some(TxgComponents {
            country: Some("United States".into()),
            ..TxgComponents::default()
        });
        let mut cross_ctry = vec![jp_addr, wrong_us];
        apply_txg_intra_shard_grounding_guard(&mut cross_ctry, &known_jp);
        assert!(
            (cross_ctry[1].score - 2.5).abs() < 1e-9,
            "wrong-country hit must be penalized even without bare country hit: {}",
            cross_ctry[1].score
        );

        // CJK 2-3 char locality tokens ("臺北市") ground locally (Unicode-safe, not Latin-only >=4 chars).
        let mut cjk_anchor = make_hit("臺北市", "locality", 25.0330, 121.5654, 8.0, 0.9);
        cjk_anchor.matched_tokens = vec!["臺北市".into()];
        let mut cjk_far = make_hit("高雄市", "locality", 22.6273, 120.3014, 7.0, 0.85);
        cjk_far.matched_tokens = vec!["高雄市".into()];
        cjk_far.conflicting_tokens = vec!["臺北市".into()];
        let mut cjk_pair = vec![cjk_anchor, cjk_far];
        apply_txg_intra_shard_grounding_guard(&mut cjk_pair, &HashMap::new());
        assert!(
            cjk_pair[1].score < 0.0,
            "2-3 char CJK locality must ground locally and penalize distant conflict: {}",
            cjk_pair[1].score
        );
    }

    #[test]
    fn intra_shard_grounding_guards_multiword_countries_components_and_regions() {
        // Multi-word country ("south africa") must NOT falsely penalize a hit whose only
        // conflicting token is the generic word "south", while full ["south","africa"] MUST.
        let mut za_hit = make_hit("South Africa", "country", -30.56, 22.94, 8.0, 0.9);
        za_hit.matched_tokens = vec!["south africa".into()];
        let mut au_south_st = make_hit("10 South St", "address", -33.87, 151.21, 10.0, 0.95);
        au_south_st.matched_tokens = vec!["south st".into()];
        au_south_st.conflicting_tokens = vec!["south".into()];
        au_south_st.components = Some(TxgComponents {
            country: Some("Australia".into()),
            ..TxgComponents::default()
        });
        let mut au_wrong_country = make_hit("10 Main St", "address", -33.87, 151.21, 10.0, 0.95);
        au_wrong_country.matched_tokens = vec!["main st".into()];
        au_wrong_country.conflicting_tokens = vec!["south".into(), "africa".into()];
        au_wrong_country.components = Some(TxgComponents {
            country: Some("Australia".into()),
            ..TxgComponents::default()
        });
        let mut multi_ctry = vec![za_hit, au_south_st, au_wrong_country];
        apply_txg_intra_shard_grounding_guard(&mut multi_ctry, &HashMap::new());
        assert!((multi_ctry[1].score - 10.0).abs() < 1e-9, "single word 'south' must not trigger country mismatch");
        assert!((multi_ctry[2].score - 3.5).abs() < 1e-9, "full phrase ['south','africa'] must penalize wrong country");

        // Component satisfaction: an address inside Auckland with 4-digit NZ postcode 1010 whose
        // centroid is >40 km from the locality hit must NOT be penalized as a dropped conflict.
        let mut akl_loc = make_hit("Auckland", "locality", -36.8485, 174.7633, 8.0, 0.9);
        akl_loc.matched_tokens = vec!["auckland".into()];
        let mut outer_addr = make_hit("10 Queen St", "address", -36.45, 174.66, 11.0, 0.95);
        outer_addr.matched_tokens = vec!["queen st".into()];
        outer_addr.conflicting_tokens = vec!["auckland".into(), "1010".into()];
        outer_addr.components = Some(TxgComponents {
            locality: Some("Auckland".into()),
            postcode: Some("1010".into()),
            country: Some("New Zealand".into()),
            ..TxgComponents::default()
        });
        let mut comp_pair = vec![akl_loc, outer_addr];
        apply_txg_intra_shard_grounding_guard(&mut comp_pair, &HashMap::new());
        assert!((comp_pair[1].score - 11.0).abs() < 1e-9, "same-metro component-satisfied locality/postcode must not be penalized");

        // Homonymous city >80 km away (Springfield, IL vs Springfield, MA) MUST still be penalized
        // even though its own `components.locality` shares the name "Springfield".
        let mut spf_ma = make_hit("Springfield", "locality", 42.1015, -72.5898, 8.0, 0.9);
        spf_ma.matched_tokens = vec!["springfield".into()];
        let mut spf_il = make_hit("10 Main St", "address", 39.7817, -89.6501, 10.0, 0.95);
        spf_il.matched_tokens = vec!["main st".into()];
        spf_il.conflicting_tokens = vec!["springfield".into()];
        spf_il.components = Some(TxgComponents {
            locality: Some("Springfield".into()),
            region: Some("Illinois".into()),
            ..TxgComponents::default()
        });
        let mut homonym_pair = vec![spf_ma, spf_il];
        apply_txg_intra_shard_grounding_guard(&mut homonym_pair, &HashMap::new());
        assert!(homonym_pair[1].score < 4.0, "homonymous city >80 km away must still be penalized: {}", homonym_pair[1].score);

        // Pass 2 must NOT allow a venue/address hit with only 1 non-country token or a self-name
        // word ("Colombo Lodge") to poison `grounded_local`.
        let mut known_nz: HashMap<String, (bool, Vec<String>)> = HashMap::new();
        known_nz.insert("new zealand".into(), (true, vec!["new zealand".into()]));
        let mut colombo_lodge = make_hit("Colombo Lodge", "venue", -43.53, 172.63, 7.0, 0.8);
        colombo_lodge.matched_tokens = vec!["colombo".into(), "christchurch".into(), "new zealand".into()];
        let mut akl_colombo = make_hit("50 Colombo St", "address", -36.85, 174.76, 10.0, 0.9);
        akl_colombo.matched_tokens = vec!["colombo st".into()];
        akl_colombo.conflicting_tokens = vec!["colombo".into()];
        let mut self_name_pair = vec![colombo_lodge, akl_colombo];
        apply_txg_intra_shard_grounding_guard(&mut self_name_pair, &known_nz);
        assert!((self_name_pair[1].score - 10.0).abs() < 1e-9, "venue self-name word 'colombo' must not ground locally");

        // Multi-AMR country hit (e.g. `日本` matched alongside a microhood `bandaicho`) must NOT
        // stuff non-macro tokens into `grounded_macro` and penalize an exact distant postcode.
        let mut known_jp: HashMap<String, (bool, Vec<String>)> = HashMap::new();
        known_jp.insert("japan".into(), (true, vec!["日本".into(), "japan".into()]));
        let mut jp_country_multi = make_hit("日本", "country", 36.5748, 139.2394, 7.2, 0.55);
        jp_country_multi.matched_tokens = vec!["bandaicho".into(), "japan".into()];
        let mut jp_pc = make_hit("770-0941", "postalcode", 34.0670, 134.5446, 11.6, 0.96);
        jp_pc.matched_tokens = vec!["770 0941".into(), "japan".into()];
        jp_pc.conflicting_tokens = vec!["bandaicho".into()];
        jp_pc.components = Some(TxgComponents {
            country: Some("日本".into()),
            region: Some("徳島県".into()),
            postcode: Some("770-0941".into()),
            ..TxgComponents::default()
        });
        let mut jp_pair = vec![jp_country_multi, jp_pc];
        apply_txg_intra_shard_grounding_guard(&mut jp_pair, &known_jp);
        assert!(
            (jp_pair[1].score - 11.6).abs() < 1e-9,
            "co-occurring microhood on country hit must not poison grounded_macro: {}",
            jp_pair[1].score
        );

        // Wrong-state postalcode (>500 km from grounded region, non-matching region component) MUST
        // still be penalized, while a same-state postalcode >500 km from its own region centroid is not.
        let mut ca_reg = make_hit("California", "region", 36.7783, -119.4179, 8.0, 0.9);
        ca_reg.matched_tokens = vec!["california".into()];
        let mut ny_pc = make_hit("10001", "postalcode", 40.7506, -73.9971, 10.0, 0.9);
        ny_pc.matched_tokens = vec!["10001".into()];
        ny_pc.conflicting_tokens = vec!["california".into()];
        ny_pc.components = Some(TxgComponents {
            region: Some("New York".into()),
            country: Some("United States".into()),
            ..TxgComponents::default()
        });
        let mut far_ca_pc = make_hit("96001", "postalcode", 40.5865, -122.3917, 10.0, 0.9);
        far_ca_pc.matched_tokens = vec!["96001".into()];
        far_ca_pc.conflicting_tokens = vec!["california".into()];
        far_ca_pc.components = Some(TxgComponents {
            region: Some("California".into()),
            country: Some("United States".into()),
            ..TxgComponents::default()
        });
        let mut reg_pcs = vec![ca_reg, ny_pc, far_ca_pc];
        apply_txg_intra_shard_grounding_guard(&mut reg_pcs, &HashMap::new());
        assert!(reg_pcs[1].score < 3.0, "wrong-state postalcode must be penalized: {}", reg_pcs[1].score);
        assert!((reg_pcs[2].score - 10.0).abs() < 1e-9, "same-state postalcode must not be penalized");

        // Broad non-city-state country (`brazil`, `is_broad = true`) must NOT be turned off by an
        // incidental homonymous town (`Brazil, Indiana`) in `results`, whereas a genuine city-state
        // (`singapore`, `is_broad = false`) MUST still ground locally.
        let mut known_br_sg: HashMap<String, (bool, Vec<String>)> = HashMap::new();
        known_br_sg.insert("brazil".into(), (true, vec!["brasil".into(), "brazil".into()]));
        known_br_sg.insert("singapore".into(), (false, vec!["singapore".into()]));
        let mut br_indiana = make_hit("10 Main St", "address", 39.5236, -87.1250, 7.0, 0.8);
        br_indiana.matched_tokens = vec!["main st".into(), "brazil".into()];
        br_indiana.components = Some(TxgComponents {
            locality: Some("Brazil".into()),
            country: Some("United States".into()),
            ..TxgComponents::default()
        });
        let mut sp_loc = make_hit("São Paulo", "locality", -23.5505, -46.6333, 8.0, 0.9);
        sp_loc.matched_tokens = vec!["sao paulo".into(), "brazil".into()];
        sp_loc.components = Some(TxgComponents {
            country: Some("Brasil".into()),
            ..TxgComponents::default()
        });
        let mut rio_far = make_hit("Rio de Janeiro", "locality", -22.9068, -43.1729, 8.5, 0.9);
        rio_far.matched_tokens = vec!["rio de janeiro".into()];
        rio_far.conflicting_tokens = vec!["brazil".into()];
        rio_far.components = Some(TxgComponents {
            country: Some("Brasil".into()),
            ..TxgComponents::default()
        });
        let mut br_hits = vec![br_indiana, sp_loc, rio_far];
        apply_txg_intra_shard_grounding_guard(&mut br_hits, &known_br_sg);
        assert!(
            (br_hits[2].score - 8.5).abs() < 1e-9,
            "broad country 'brazil' must not ground locally at Sao Paulo even when Brazil, IN is present: {}",
            br_hits[2].score
        );

        let mut sg_loc = make_hit("Singapore", "locality", 1.3521, 103.8198, 8.0, 0.9);
        sg_loc.matched_tokens = vec!["singapore".into()];
        let mut far_sg_conflict = make_hit("Orchard Rd", "street", 3.1390, 101.6869, 8.0, 0.9);
        far_sg_conflict.matched_tokens = vec!["orchard rd".into()];
        far_sg_conflict.conflicting_tokens = vec!["singapore".into()];
        let mut sg_hits = vec![sg_loc, far_sg_conflict];
        apply_txg_intra_shard_grounding_guard(&mut sg_hits, &known_br_sg);
        assert!(
            sg_hits[1].score < 1.5,
            "city-state 'singapore' (is_broad=false) must still ground locally: {}",
            sg_hits[1].score
        );
    }
}
