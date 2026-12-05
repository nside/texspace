use std::collections::{HashMap, HashSet};
use std::time::Instant;

use anyhow::Result;
use texspace_index::{EntityRecord, HouseMatchKind, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, haversine_meters};
use texspace_text::{
    expand_autocomplete_prefix_variants, is_bare_street_affix, normalize_attribute,
    normalize_housenumber, split_comma_admin_prefix, strip_directional_affix,
    strip_romance_street_connectors, tokenize,
};

use crate::{execute_query, QueryOptions, QueryTimingsMs, SearchResponse, SearchResult};

/// Sub-3ms incremental typeahead / autocomplete engine:
///   - Address prefix mode (`"4865 Miss"`, `"4865 Mission St San F"`): viewport-local & B-tree
///     attribute prefix street scan + immediate 3-tier parcel/address/interpolation resolution.
///   - Place/POI/Street/ZIP prefix mode (`"San Fran"`, `"Golden G"`, `"Honol"`, `"9411"`):
///     SQLite B-tree prefix range scan (`norm >= prefix AND norm < upper`) + viewport focus bias
///     + popularity/specificity ranking, with typo-tolerant TEXSPACE fallback when prefix misses.
pub fn execute_autocomplete(
    reader: &IndexReader,
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: text.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let mut raw: Vec<SearchResult> = Vec::new();

    // Mode 1: Leading house number + optional street prefix (`"233 "`, `"10 D"`, `"4865 Miss"`, `"4865 Mission St San F"`)
    let leading_hn = parse_positive_housenumber(&tokens[0]);
    if let Some(hn) = leading_hn {
        let (street_prefix, context_prefix) = if tokens.len() >= 2 {
            split_street_and_context_prefix(&tokens[1..])
        } else {
            (String::new(), None)
        };
        let street_variants = expand_autocomplete_prefix_variants(&street_prefix);
        let street_pref_nodir = strip_directional_affix(&street_prefix);
        // 1a. Fast viewport-local street prefix scan when `focus_point` is given (< 0.5 ms).
        // Supports even 0–1 char street prefixes (`"233 "`, `"10 D"`, `"233 S"`) near the user's
        // viewport by probing exact house numbers on nearby streets within ~2.8 km!
        if let Some((fla, flo)) = opts.focus_point {
            let mut by_key: HashMap<(String, i64), Vec<i64>> = HashMap::new();
            let mut rep_info: HashMap<(String, i64), (String, f64, f64, f64)> = HashMap::new();
            let radii: &[f64] = if street_prefix.len() >= 2 {
                &[0.028_f64, 0.08_f64]
            } else {
                &[0.025_f64]
            };
            for &radius_deg in radii {
                let dlat = radius_deg;
                let dlon = dlat / fla.to_radians().cos().abs().max(0.2);
                let local_streets = reader.fetch_local_entities_in_bbox(
                    &[Layer::Street],
                    fla - dlat,
                    flo - dlon,
                    fla + dlat,
                    flo + dlon,
                    2_500,
                )?;
                for s in &local_streets {
                    if !in_boundary_rect(opts.boundary_rect, s.lat, s.lon) {
                        continue;
                    }
                    let sn = normalize_attribute(&s.name);
                    let sn_nodir = strip_directional_affix(&sn);
                    let sn_norom = strip_romance_street_connectors(&sn);
                    let matches_pref = street_prefix.is_empty()
                        || street_variants.iter().any(|vp| {
                            sn.starts_with(vp)
                                || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(vp))
                                || sn_norom.as_deref().is_some_and(|nr| nr.starts_with(vp))
                        })
                        || street_pref_nodir.as_deref().is_some_and(|np| {
                            !np.is_empty()
                                && (sn.starts_with(np)
                                    || sn_nodir.as_deref().is_some_and(|nd| nd.starts_with(np)))
                        });
                    if matches_pref {
                        // Bucket by ~4 km tile so identically-named streets in adjacent communes
                        // (e.g. `"Rue Émile Zola"` in La Courneuve vs Saint-Denis) both surface.
                        let tile = ((s.lat * 25.0).round() as i64) * 100_000
                            + ((s.lon * 25.0).round() as i64);
                        let key = (sn, tile);
                        let ids = by_key.entry(key.clone()).or_default();
                        if !ids.contains(&s.entity_id) {
                            ids.push(s.entity_id);
                        }
                        let d_new = haversine_meters(fla, flo, s.lat, s.lon);
                        rep_info
                            .entry(key)
                            .and_modify(|cur| {
                                if d_new < haversine_meters(fla, flo, cur.1, cur.2) {
                                    *cur = (s.name.clone(), s.lat, s.lon, s.popularity);
                                }
                            })
                            .or_insert_with(|| (s.name.clone(), s.lat, s.lon, s.popularity));
                    }
                }
                if !by_key.is_empty() {
                    break;
                }
            }
            let mut matched_keys: Vec<((String, i64), f64)> = rep_info
                .iter()
                .map(|(k, (_, la, lo, _))| (k.clone(), haversine_meters(fla, flo, *la, *lo)))
                .collect();
            matched_keys.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
            let probe_cap = if street_prefix.len() >= 2 {
                limit * 6
            } else {
                220
            };
            matched_keys.truncate(probe_cap);

            for (key, dist_m) in matched_keys {
                let ids = &by_key[&key];
                let (st_name, _, _, pop) = &rep_info[&key];
                if let Ok(Some(hit)) =
                    reader.resolve_house_number_pooled(ids, &hn, &[], opts.focus_point)
                {
                    if !in_boundary_rect(opts.boundary_rect, hit.lat, hit.lon) {
                        continue;
                    }
                    // For ultra-short prefixes (0–1 street chars), require an exact rooftop/parcel
                    // match so we don't spam interpolated guesses on every nearby street.
                    if street_prefix.len() < 2
                        && !matches!(
                            hit.kind,
                            HouseMatchKind::ParcelExact | HouseMatchKind::AddressExact
                        )
                    {
                        continue;
                    }
                    let res = build_address_suggestion(
                        reader,
                        hit.street_entity_id,
                        st_name,
                        *pop,
                        hit,
                        &street_prefix,
                        &key.0,
                        Some(dist_m / 1000.0),
                        context_prefix.as_deref(),
                    )?;
                    if let Some(r) = res {
                        raw.push(r);
                    }
                }
            }
        }

        if street_prefix.len() >= 2 {
            // 1b. Global B-tree prefix scan on `attributes(norm)` (uses S2 focus cover when `focus_point`
            //     is set so popular street names like "mission st" immediately resolve in-viewport segments).
            if raw.len() < limit {
                let mut prefix_attrs: Vec<(u32, String, u32)> = Vec::new();
                let mut seen_aids: HashSet<u32> = HashSet::new();
                for vp in &street_variants {
                    for (aid, anorm, cnt) in reader.lookup_attributes_by_prefix(vp, 24)? {
                        if seen_aids.insert(aid) {
                            prefix_attrs.push((aid, anorm, cnt));
                        }
                    }
                }
                let focus_fp = opts
                    .focus_point
                    .map(|(fla, flo)| cover_point(fla, flo, 25_000.0, 8));
                let unfocused_cap = if opts.focus_point.is_none() { 24 } else { 8 };
                let mut cand_eids: Vec<i64> = Vec::new();
                let mut eid_to_attr: HashMap<i64, String> = HashMap::new();
                for (aid, anorm, _cnt) in &prefix_attrs {
                    let mut fetched_eids = Vec::new();
                    if let Some(fp) = &focus_fp {
                        fetched_eids.extend(reader.lookup_entities_for_attr_focus(*aid, fp, 12)?);
                    }
                    if fetched_eids.len() < 4 {
                        fetched_eids.extend(reader.lookup_entities_for_attr(*aid, unfocused_cap)?);
                    }
                    for eid in fetched_eids {
                        if eid_to_attr.insert(eid, anorm.clone()).is_none() {
                            cand_eids.push(eid);
                        }
                    }
                }
                let ents = reader.fetch_entities_by_ids(&cand_eids)?;
                let mut by_key: HashMap<(String, i64), Vec<&EntityRecord>> = HashMap::new();
                for e in &ents {
                    if e.layer != Layer::Street
                        || !in_boundary_rect(opts.boundary_rect, e.lat, e.lon)
                    {
                        continue;
                    }
                    let tile = ((e.lat * 20.0).round() as i64) * 100_000
                        + ((e.lon * 20.0).round() as i64);
                    by_key
                        .entry((normalize_attribute(&e.name), tile))
                        .or_default()
                        .push(e);
                }

                // Cap tiles probed per shard to top-20 (prioritizing focus proximity or street popularity).
                let mut tile_groups: Vec<((String, i64), Vec<&EntityRecord>)> =
                    by_key.into_iter().collect();
                if let Some((fla, flo)) = opts.focus_point {
                    tile_groups.sort_unstable_by(|a, b| {
                        let da = haversine_meters(fla, flo, a.1[0].lat, a.1[0].lon);
                        let db = haversine_meters(fla, flo, b.1[0].lat, b.1[0].lon);
                        da.total_cmp(&db)
                    });
                } else {
                    tile_groups.sort_unstable_by(|a, b| {
                        let pa = a.1.iter().map(|s| s.popularity).fold(0.0f64, f64::max);
                        let pb = b.1.iter().map(|s| s.popularity).fold(0.0f64, f64::max);
                        pb.total_cmp(&pa).then_with(|| b.1.len().cmp(&a.1.len()))
                    });
                }
                tile_groups.truncate(20);

                for ((sn, _tile), segs) in tile_groups {
                    let ids: Vec<i64> = segs.iter().map(|s| s.entity_id).collect();
                    let geoms: Vec<_> = segs.iter().filter_map(|s| s.geometry.as_ref()).collect();
                    if let Ok(Some(hit)) =
                        reader.resolve_house_number_pooled(&ids, &hn, &geoms, opts.focus_point)
                    {
                        let rep = segs
                            .iter()
                            .copied()
                            .find(|s| s.entity_id == hit.street_entity_id)
                            .unwrap_or(segs[0]);
                        let dist_km = opts
                            .focus_point
                            .map(|(fla, flo)| haversine_meters(fla, flo, hit.lat, hit.lon) / 1000.0);
                        if let Some(r) = build_address_suggestion(
                            reader,
                            rep.entity_id,
                            &rep.name,
                            rep.popularity,
                            hit,
                            &street_prefix,
                            &sn,
                            dist_km,
                            context_prefix.as_deref(),
                        )? {
                            raw.push(r);
                        }
                    }
                }
            }
        }
    }

    // Mode 2: Place / City / Landmark / Street / PostalCode prefix (`"San Fran"`, `"Golden G"`, `"9411"`, `"Siracusa, It"`).
    if raw.len() < limit {
        let comma_admin = split_comma_admin_prefix(text);
        let (norm_prefix, admin_ctx) = match &comma_admin {
            Some((p, a)) => (p.clone(), Some(a.as_str())),
            None => (tokens.join(" "), None),
        };
        if norm_prefix.len() >= 2 {
            let prefix_variants = expand_autocomplete_prefix_variants(&norm_prefix);
            let mut prefix_attrs: Vec<(u32, String, u32)> = Vec::new();
            let mut seen_aids: HashSet<u32> = HashSet::new();
            for vp in &prefix_variants {
                for (aid, anorm, cnt) in reader.lookup_attributes_by_prefix(vp, 32)? {
                    if seen_aids.insert(aid) {
                        prefix_attrs.push((aid, anorm, cnt));
                    }
                }
            }
            let focus_fp = opts
                .focus_point
                .map(|(fla, flo)| cover_point(fla, flo, 25_000.0, 8));
            let mut cand_eids: Vec<i64> = Vec::new();
            let mut eid_to_attr: HashMap<i64, String> = HashMap::new();
            let unfocused_ent_cap = if opts.focus_point.is_none() { 20 } else { 8 };
            for (aid, anorm, _cnt) in &prefix_attrs {
                let mut fetched_eids = Vec::new();
                if let Some(fp) = &focus_fp {
                    fetched_eids.extend(reader.lookup_entities_for_attr_focus(*aid, fp, 12)?);
                }
                if fetched_eids.len() < 4 {
                    fetched_eids.extend(reader.lookup_entities_for_attr(*aid, unfocused_ent_cap)?);
                }
                for eid in fetched_eids {
                    if eid_to_attr.insert(eid, anorm.clone()).is_none() {
                        cand_eids.push(eid);
                    }
                }
            }
            if !cand_eids.is_empty() {
                let ents = reader.fetch_entities_by_ids(&cand_eids)?;
                let mut street_loc_budget = if norm_prefix.len() >= 8 { 6usize } else { 0usize };
                for ent in ents {
                    if !in_boundary_rect(opts.boundary_rect, ent.lat, ent.lon) {
                        continue;
                    }
                    let mut label = format_autocomplete_entity_label(reader, &ent)?;
                    // For long unfocused street prefixes (`"Holloway Roa"`, `"Aalbersestra"`),
                    // gently break ties between streets using enclosing metro popularity (`<= 0.65`)
                    // without ever letting bare streets outrank cities, airports, or landmarks!
                    let mut street_loc_boost = 0.0;
                    if opts.focus_point.is_none()
                        && ent.layer == Layer::Street
                        && street_loc_budget > 0
                    {
                        street_loc_budget -= 1;
                        if let Ok(Some((loc_name, loc_pop))) =
                            crate::reverse::resolve_enclosing_locality_info(reader, ent.lat, ent.lon)
                        {
                            street_loc_boost = loc_pop * 0.65;
                            if !label
                                .to_ascii_lowercase()
                                .contains(&loc_name.to_ascii_lowercase())
                            {
                                label = format!("{label}, {loc_name}");
                            }
                        }
                    }
                    let mut admin_bonus = 0.0;
                    if let Some(actx) = admin_ctx {
                        let lbl_norm = normalize_attribute(&label);
                        if lbl_norm
                            .split_whitespace()
                            .any(|w| w.starts_with(actx))
                            || lbl_norm.contains(actx)
                        {
                            admin_bonus = 2.5;
                        } else {
                            continue;
                        }
                    }
                    let anorm = eid_to_attr
                        .get(&ent.entity_id)
                        .cloned()
                        .unwrap_or_else(|| normalize_attribute(&ent.name));
                    let completeness =
                        (norm_prefix.len() as f64 / anorm.len().max(1) as f64).min(1.0);
                    let exact_bonus = if prefix_variants.iter().any(|v| v == &anorm) {
                        1.4
                    } else {
                        0.0
                    };
                    let focus_bias = match opts.focus_point {
                        Some((fla, flo)) => {
                            let d_km = haversine_meters(fla, flo, ent.lat, ent.lon) / 1000.0;
                            1.8 / (1.0 + d_km / 5.0) + 1.4 / (1.0 + d_km / 30.0)
                        }
                        None => 0.0,
                    };
                    let wof_loc_bonus =
                        if ent.source == Source::Wof && ent.layer == Layer::Locality {
                            1.6
                        } else {
                            0.0
                        };
                    let overture_pen = if ent.source == Source::Overture { 1.1 } else { 0.0 };
                    let score = completeness * 2.4
                        + exact_bonus
                        + admin_bonus
                        + street_loc_boost
                        + ent.popularity * 2.8
                        + layer_autocomplete_weight(ent.layer)
                        + wof_loc_bonus
                        + focus_bias
                        - overture_pen;
                    raw.push(SearchResult {
                        entity_id: ent.entity_id,
                        source: ent.source,
                        layer: ent.layer,
                        source_id: ent.source_id,
                        name: ent.name,
                        label,
                        lat: ent.lat,
                        lon: ent.lon,
                        score,
                        confidence: (score / 9.5).clamp(0.25, 0.99),
                        match_type: "autocomplete".to_string(),
                        match_level: "autocomplete".to_string(),
                        housenumber: None,
                        unit: None,
                        apn: None,
                        parcel_geometry: None,
                        matched_attributes: vec![anorm],
                        matched_tokens: tokens.clone(),
                        unmatched_tokens: Vec::new(),
                        conflicting_tokens: Vec::new(),
                        rank_features: None,
                        bbox: None,
                        polygon: None,
                        geometry: None,
                        zoom: None,
                    });
                }
            }

            // Viewport-local POI/Street prefix boost when `focus_point` is set (tight inner box first).
            if admin_ctx.is_none()
                && let Some((fla, flo)) = opts.focus_point
            {
                let dlat = 0.028;
                let dlon = dlat / fla.to_radians().cos().abs().max(0.2);
                let locals = reader.fetch_local_entities_in_bbox(
                    &[Layer::Campus, Layer::Landmark, Layer::Venue, Layer::Street],
                    fla - dlat,
                    flo - dlon,
                    fla + dlat,
                    flo + dlon,
                    2_500,
                )?;
                for ent in locals {
                    if !in_boundary_rect(opts.boundary_rect, ent.lat, ent.lon) {
                        continue;
                    }
                    let en = normalize_attribute(&ent.name);
                    let en_norom = strip_romance_street_connectors(&en);
                    let matched = prefix_variants.iter().any(|vp| {
                        en.starts_with(vp)
                            || en_norom.as_deref().is_some_and(|nr| nr.starts_with(vp))
                    });
                    if !matched {
                        continue;
                    }
                    let d_km = haversine_meters(fla, flo, ent.lat, ent.lon) / 1000.0;
                    let completeness =
                        (norm_prefix.len() as f64 / en.len().max(1) as f64).min(1.0);
                    let score = completeness * 2.6
                        + ent.popularity * 2.0
                        + layer_autocomplete_weight(ent.layer)
                        + 2.0 / (1.0 + d_km / 5.0)
                        + 1.4 / (1.0 + d_km / 25.0)
                        - if ent.source == Source::Overture { 0.35 } else { 0.0 };
                    raw.push(SearchResult {
                        entity_id: ent.entity_id,
                        source: ent.source,
                        layer: ent.layer,
                        source_id: ent.source_id,
                        name: ent.name.clone(),
                        label: ent.name,
                        lat: ent.lat,
                        lon: ent.lon,
                        score,
                        confidence: (score / 9.5).clamp(0.25, 0.99),
                        match_type: "autocomplete".to_string(),
                        match_level: "autocomplete".to_string(),
                        housenumber: None,
                        unit: None,
                        apn: None,
                        parcel_geometry: None,
                        matched_attributes: vec![en],
                        matched_tokens: tokens.clone(),
                        unmatched_tokens: Vec::new(),
                        conflicting_tokens: Vec::new(),
                        rank_features: None,
                        bbox: None,
                        polygon: None,
                        geometry: None,
                        zoom: None,
                    });
                }
            }
        }
    }

    // Mode 3: Typo-tolerant fallback if prefix scans returned fewer than 2 hits on a >= 5 char query.
    if raw.len() < 2 && text.trim().len() >= 5 {
        let mut fallback_opts = opts.clone();
        fallback_opts.limit = limit;
        fallback_opts.explain = false;
        if let Ok(sr) = execute_query(reader, text, &fallback_opts) {
            raw.extend(sr.results);
        }
    }

    raw.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut results = Vec::with_capacity(limit);
    for cand in raw {
        if !seen_ids.insert(cand.source_id.clone()) {
            continue;
        }
        let dup_label = results.iter().any(|existing: &SearchResult| {
            existing.label.eq_ignore_ascii_case(&cand.label)
                && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 200.0
        });
        if !dup_label {
            results.push(cand);
            if results.len() >= limit {
                break;
            }
        }
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(SearchResponse {
        query: text.to_string(),
        results,
        timings: QueryTimingsMs {
            subsequence_ms: 0.0,
            texspace_dfs_ms: 0.0,
            resolve_rank_ms: elapsed_ms,
            total_ms: elapsed_ms,
        },
        explain: None,
    })
}

fn parse_positive_housenumber(tok: &str) -> Option<String> {
    let norm = normalize_housenumber(tok);
    let val: i64 = norm
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()?;
    if (1..=99_999).contains(&val)
        && norm.len() <= 6
        && norm.chars().filter(|c| c.is_ascii_alphabetic()).count() <= 1
    {
        Some(norm)
    } else {
        None
    }
}

/// Split tokens after a house number into `(street_prefix, optional_trailing_context_prefix)`.
/// E.g. `["mission", "st", "san", "f"]` -> `("mission st", Some("san f"))`,
/// `["miss"]` -> `("miss", None)`.
pub(crate) fn split_street_and_context_prefix(rest: &[String]) -> (String, Option<String>) {
    for (i, tok) in rest.iter().enumerate() {
        if i >= 1 && is_bare_street_affix(tok) && !matches!(tok.as_str(), "n" | "s" | "e" | "w") {
            let street = rest[..=i].join(" ");
            let ctx = if i + 1 < rest.len() {
                Some(rest[i + 1..].join(" "))
            } else {
                None
            };
            return (street, ctx);
        }
    }
    (rest.join(" "), None)
}

#[allow(clippy::too_many_arguments)]
fn build_address_suggestion(
    reader: &IndexReader,
    street_entity_id: i64,
    street_name: &str,
    popularity: f64,
    hit: texspace_index::HouseNumberResolution,
    street_prefix: &str,
    street_norm: &str,
    dist_km: Option<f64>,
    context_prefix: Option<&str>,
) -> Result<Option<SearchResult>> {
    let name = format!("{} {}", hit.housenumber, street_name);
    let mut label = name.clone();
    // Enrich with enclosing locality (boundary-respecting PIP + consolidated city-county support)
    // and postcode so suggestions near city borders match `/v1/search`, `/v1/verify`, and `/v1/reverse`.
    let mut ctx_parts: Vec<String> = Vec::new();
    let mut loc_pop = 0.0f64;
    if let Ok(Some((loc, pop))) =
        crate::reverse::resolve_enclosing_locality_info(reader, hit.lat, hit.lon)
    {
        ctx_parts.push(loc);
        loc_pop = pop;
    }
    if !hit.postcode.is_empty() {
        ctx_parts.push(hit.postcode.clone());
    }
    if !ctx_parts.is_empty() {
        label = format!("{}, {}", name, ctx_parts.join(", "));
    }

    // If caller typed a trailing city/ZIP prefix (`"4865 Mission St San F"`), filter to matching context.
    let mut ctx_bonus = 0.0;
    if let Some(cp) = context_prefix {
        let lbl_norm = normalize_attribute(&label);
        if lbl_norm.contains(cp) {
            ctx_bonus = 2.0;
        } else {
            return Ok(None);
        }
    }

    let completeness = (street_prefix.len() as f64 / street_norm.len().max(1) as f64).min(1.0);
    let tier_bonus = match hit.kind {
        HouseMatchKind::ParcelExact => 2.4,
        HouseMatchKind::AddressExact => 2.0,
        HouseMatchKind::StreetInterpolated => 1.2,
    };
    let focus_bias = dist_km
        .map(|d| 1.8 / (1.0 + d / 5.0) + 1.2 / (1.0 + d / 25.0))
        .unwrap_or(0.0);
    // When unfocused, weight by enclosing metro/city popularity so major cities (`New York`,
    // `Melbourne`, `London`, `Vancouver`, `Austin`) outrank tiny rural towns sharing a street name.
    let loc_pop_boost = if dist_km.is_none() {
        loc_pop * 2.8
    } else {
        loc_pop * 0.35
    };
    let score = 3.2
        + completeness * 2.4
        + tier_bonus
        + popularity.max(0.4)
        + focus_bias
        + loc_pop_boost
        + ctx_bonus;
    let (layer, source, source_id) = match hit.kind {
        HouseMatchKind::ParcelExact => (
            Layer::Parcel,
            Source::Parcels,
            format!(
                "parcel:{}:{}",
                hit.parcel_id.unwrap_or(0),
                hit.apn.as_deref().unwrap_or("")
            ),
        ),
        HouseMatchKind::AddressExact => (
            Layer::Address,
            Source::OpenAddresses,
            format!("addr:{}:{}", street_entity_id, hit.housenumber),
        ),
        HouseMatchKind::StreetInterpolated => (
            Layer::Address,
            Source::Osm,
            format!("interp:{}:{}", street_entity_id, hit.housenumber),
        ),
    };
    let parcel_geometry = hit
        .parcel_geom
        .as_ref()
        .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
    let match_level = match hit.kind {
        HouseMatchKind::ParcelExact => "parcel",
        HouseMatchKind::AddressExact => "rooftop",
        HouseMatchKind::StreetInterpolated => {
            if hit.building_snapped {
                "interpolated_building"
            } else {
                "interpolated"
            }
        }
    }
    .to_string();
    Ok(Some(SearchResult {
        entity_id: street_entity_id,
        source,
        layer,
        source_id,
        name,
        label,
        lat: hit.lat,
        lon: hit.lon,
        score,
        confidence: (score / 10.5).clamp(0.35, 0.99),
        match_type: hit.kind.as_str().to_string(),
        match_level,
        housenumber: Some(hit.housenumber),
        unit: None,
        apn: hit.apn,
        parcel_geometry,
        matched_attributes: vec![street_norm.to_string()],
        matched_tokens: vec![street_prefix.to_string()],
        unmatched_tokens: Vec::new(),
        conflicting_tokens: Vec::new(),
        rank_features: None,
        bbox: None,
        polygon: None,
        geometry: None,
        zoom: None,
    }))
}

fn format_autocomplete_entity_label(reader: &IndexReader, ent: &EntityRecord) -> Result<String> {
    if ent.parents.is_empty() {
        return Ok(ent.name.clone());
    }
    let labels = reader.fetch_wof_labels(&ent.parents)?;
    let mut parts = vec![ent.name.clone()];
    for &pid in &ent.parents {
        if let Some(lbl) = labels.get(&pid) {
            if lbl.layer == Layer::County {
                continue;
            }
            let txt = if matches!(lbl.layer, Layer::Region | Layer::Country)
                && !lbl.shortcode.is_empty()
            {
                lbl.shortcode.clone()
            } else {
                lbl.name.clone()
            };
            if !parts.iter().any(|p| p.eq_ignore_ascii_case(&txt)) {
                parts.push(txt);
            }
        }
    }
    Ok(parts.join(", "))
}

fn layer_autocomplete_weight(layer: Layer) -> f64 {
    match layer {
        Layer::Locality => 2.2,
        Layer::Region => 1.8,
        Layer::PostalCode => 1.6,
        Layer::Landmark | Layer::Campus => 1.7,
        Layer::Macrohood | Layer::Neighbourhood => 1.5,
        Layer::Venue => 1.1,
        Layer::Street => 0.9,
        Layer::County => 0.7,
        Layer::Country => 0.5,
        _ => 1.0,
    }
}

fn in_boundary_rect(rect: Option<(f64, f64, f64, f64)>, lat: f64, lon: f64) -> bool {
    match rect {
        Some((min_la, min_lo, max_la, max_lo)) => {
            lat >= min_la && lat <= max_la && lon >= min_lo && lon <= max_lo
        }
        None => true,
    }
}
