//! Entity selection within resolved AMRs and house-number / directional token helpers.

use texspace_index::EntityRecord;
use texspace_ingest::{Layer, Source};
use texspace_spatial::{haversine_meters, Footprint};
use texspace_text::{
    extract_query_directional as extract_query_directional_span,
    is_house_number_adjacent as is_house_number_adjacent_span, normalize_attribute,
    parse_adjacent_house_range as parse_adjacent_house_range_span,
};

use super::scoring::is_container_layer;
use crate::search::Amr;

pub(super) fn is_lga_council_name(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.starts_with("city of ")
        || low.starts_with("town of ")
        || low.starts_with("shire of ")
        || low.starts_with("municipality of ")
        || low.starts_with("london borough of ")
        || low.ends_with(" council")
        || low.ends_with(" shire")
}

pub(super) fn strip_lga_wrapper(norm: &str) -> &str {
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

pub(super) fn is_trailing_admin_qualifier(tokens: &[String], idx: usize, covered_mask: u64) -> bool {
    if idx == 0 || (idx - 1) >= 64 || (covered_mask & (1u64 << (idx - 1))) == 0 {
        return false;
    }
    matches!(
        tokens[idx].as_str(),
        "prefecture" | "region" | "province" | "municipality" | "oblast"
    )
}

pub(super) fn parse_adjacent_house_range(
    tokens: &[String],
    tok_idx: usize,
    street_sub: &texspace_text::Subsequence,
) -> Option<(String, String, usize)> {
    parse_adjacent_house_range_span(tokens, tok_idx, street_sub.start, 40)
}

pub(crate) fn is_house_number_adjacent(
    tokens: &[String],
    tok_idx: usize,
    street_sub: &texspace_text::Subsequence,
) -> bool {
    is_house_number_adjacent_span(tokens, tok_idx, street_sub.start, street_sub.len)
}

pub(crate) fn effective_housenumber_for_street(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_sub: &texspace_text::Subsequence,
) -> (String, usize) {
    texspace_text::effective_housenumber_for_street(tokens, tok_idx, hn, street_sub.start)
}

pub(super) fn extract_query_directional(
    tokens: &[String],
    street_sub: &texspace_text::Subsequence,
) -> (Option<&'static str>, bool) {
    extract_query_directional_span(tokens, street_sub.start, street_sub.len)
}


pub(super) fn select_top_entities_single_amr<'a>(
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
    let has_major_macro_admin = group.iter().any(|e| {
        matches!(e.layer, Layer::Country | Layer::Region | Layer::Locality) && e.popularity >= 0.75
    });
    let has_canonical_poi = group.iter().any(|e| {
        e.source != Source::Overture
            && matches!(e.layer, Layer::Campus | Layer::Landmark | Layer::Venue)
    });

    let has_local_admin_or_place = focus_center.is_some_and(|(fla, flo)| {
        group.iter().any(|e| {
            matches!(
                e.layer,
                Layer::Country
                    | Layer::Region
                    | Layer::County
                    | Layer::Locality
                    | Layer::Macrohood
                    | Layer::Neighbourhood
                    | Layer::Microhood
                    | Layer::PostalCode
                    | Layer::Campus
                    | Layer::Landmark
            ) && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
        })
    });
    let has_local_admin_division = focus_center.is_some_and(|(fla, flo)| {
        group.iter().any(|e| {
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
                    | Layer::Microhood
            ) && haversine_meters(e.lat, e.lon, fla, flo) <= 4_000.0
        })
    });

    let mut scored: Vec<(&'a EntityRecord, f64)> = group
        .iter()
        .map(|e| {
            let near_focus = focus_center
                .is_some_and(|(fla, flo)| haversine_meters(e.lat, e.lon, fla, flo) <= 10_000.0);
            let eff_demote_street = !has_house_number
                && !has_suffix
                && has_admin_or_place
                && (!near_focus || has_local_admin_or_place || has_major_macro_admin);
            let eff_has_admin_div =
                has_admin_division && (!near_focus || has_local_admin_division || has_major_macro_admin);
            let mut s = intra_amr_entity_score(
                e,
                attr_norm,
                focus_center,
                eff_demote_street,
                eff_has_admin_div,
                has_exact_name_admin,
                has_major_macro_admin,
                has_canonical_poi,
            );
            if let Some((fla, flo)) = focus_center {
                let d_km = haversine_meters(e.lat, e.lon, fla, flo) / 1000.0;
                s += 1.10 / (1.0 + d_km / 5.0)
                    + 0.85 / (1.0 + d_km / 25.0)
                    + 0.65 / (1.0 + d_km / 400.0);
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

pub(super) fn select_primary_entity<'a>(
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
        let has_major_macro_admin = group.iter().any(|e| {
            matches!(e.layer, Layer::Country | Layer::Region | Layer::Locality)
                && e.popularity >= 0.75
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
                    has_major_macro_admin,
                    has_canonical_poi,
                );
                let sb = intra_amr_entity_score(
                    b,
                    attr_norm,
                    focus_center,
                    !has_house_number && !has_suffix && has_admin_or_place,
                    has_admin_division,
                    has_exact_name_admin,
                    has_major_macro_admin,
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

#[allow(clippy::too_many_arguments)]
pub(super) fn intra_amr_entity_score(
    ent: &EntityRecord,
    attr_norm: &str,
    focus_center: Option<(f64, f64)>,
    demote_bare_street: bool,
    has_wof_admin: bool,
    has_exact_name_admin: bool,
    has_major_macro_admin: bool,
    has_canonical_poi: bool,
) -> f64 {
    let mut base = entity_selection_score(ent, focus_center);
    if demote_bare_street && ent.layer == Layer::Street {
        // Demote obscure bare-word alleys named after a city/state (e.g. street "Pasadena")
        // beneath the city/state itself while leaving real named streets unaffected when no
        // admin place shares the same attribute.
        base -= 5.0;
    }
    if has_major_macro_admin
        && matches!(
            ent.layer,
            Layer::Macrohood | Layer::Neighbourhood | Layer::Microhood
        )
        && ent.popularity < 0.70
    {
        // Never let a lower-prominence macrohood/neighbourhood (`Sydney` CBD macrohood,
        // `Alexandria` neighbourhood, or `Costa Rica` neighbourhood) shadow a major city/country
        // (`Sydney` Locality pop 0.97, `الإسكندرية` Locality pop 0.97, `Costa Rica` Country).
        base -= 5.5;
    }
    let is_admin_division = is_container_layer(ent.layer)
        || matches!(ent.layer, Layer::Neighbourhood | Layer::Microhood);
    if has_wof_admin && !is_admin_division {
        if ent.source == Source::Overture {
            // Never let an Overture POI literally named after a country/state/city (e.g.
            // Landmark `"Germany"`, `"New York"`, `"Springfield"`) shadow the canonical
            // Country/Region/Locality within the same AMR! (`-10.0` ensures `Landmark` 8.5
            // stays strictly below `Country` 1.8 and `Region` 2.8.)
            base -= 10.0;
        } else if ent.source == Source::Geonames
            && (has_exact_name_admin || normalize_attribute(&ent.name) != attr_norm)
        {
            // Never let a GeoNames landmark shadow a city/region literally named `attr_norm`
            // (e.g. `"Manchester"` city vs a same-name GeoNames station/landmark), while keeping
            // shortcode-only conflicts like IATA airport `"SFO"` vs region shortcode `"SFO"` intact.
            base -= 5.5;
        }
    }
    if has_canonical_poi && ent.source == Source::Overture && !is_admin_division {
        // Prefer canonical OSM/GeoNames/WOF landmarks over duplicate Overture POIs, without
        // ever penalizing Overture administrative divisions (Locality/Region/Country).
        base -= 2.0;
    }
    base
}

/// Detect synthetic Overture city+state placeholder POIs (e.g. Landmark `"New York, NY"`,
/// `"Austin, Tx"`, `"Fresno, Calif."`, `"Dublin, GA"`) so they never overshadow real
/// neighbourhoods/microhoods (`"Harlem, New York, NY"`) or canonical cities (`"Austin, Texas"`).
pub(crate) fn is_overture_city_state_placeholder_ent(ent: &EntityRecord) -> bool {
    if ent.source != Source::Overture
        || !matches!(ent.layer, Layer::Landmark | Layer::Venue)
        || !ent.name.contains(',')
    {
        return false;
    }
    let norm = normalize_attribute(&ent.name);
    let toks: Vec<&str> = norm.split_whitespace().collect();
    if toks.len() < 2 || toks.len() > 4 {
        return false;
    }
    let last = toks[toks.len() - 1];
    last.len() == 2
        && last.bytes().all(|b| b.is_ascii_alphabetic())
        && !texspace_text::is_bare_street_affix(last)
}

pub(super) fn entity_selection_score(ent: &EntityRecord, focus_center: Option<(f64, f64)>) -> f64 {
    let dist_penalty = match focus_center {
        Some((fla, flo)) => {
            let d_km = haversine_meters(ent.lat, ent.lon, fla, flo) / 1000.0;
            (d_km / 10.0).min(3.5) * 0.35
        }
        None => 0.0,
    };
    let placeholder_pen = if is_overture_city_state_placeholder_ent(ent) {
        6.0
    } else {
        0.0
    };
    // Specificity strictly dominates enclosing container popularity so a matched
    // Landmark / Neighbourhood / Macrohood / Street is never overshadowed by its parent city.
    ent.layer.specificity_weight() * 10.0 + ent.popularity * 0.8 - dist_penalty - placeholder_pen
}
