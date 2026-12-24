//! Admin hierarchy resolution (TXG v2 O(1) precomputed full-res parents + exact PIP point fallback),
//! label formatting, and geometry helpers.

use std::collections::HashMap;

use geo::{BoundingRect, Contains, Geometry, Point};
use texspace_spatial::{geometry_to_compact_geojson, haversine_meters};
use texspace_text::normalize_attribute;

use crate::codec::NO_ADMIN;
use crate::format::*;
use super::types::*;

/// Pack-time sublocality name from slot 4 of `e.parent_admins`, if present.
#[inline]
pub(super) fn sublocality_name<'a>(macros: &'a [TxgAdmin], e: &TxgEntity) -> Option<&'a str> {
    (e.parent_admins[4] != NO_ADMIN)
        .then(|| macros.get(e.parent_admins[4] as usize).map(|a| a.name.as_str()))
        .flatten()
}

/// O(1) TXG v4 admin hierarchy lookup using build-time 5-slot full-resolution PIP parent indices
/// on `TxgEntity` (`[country, region, county, locality, sublocality]`) + optional rooftop override.
pub(super) fn resolve_txg_admin_for_entity(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
    parents: [u32; 5],
    locality_override: u32,
) -> TxgComponents {
    let get_macro = |idx: u32| -> Option<String> {
        (idx != NO_ADMIN)
            .then(|| macros.get(idx as usize).map(|a| a.name.clone()))
            .flatten()
    };
    let loc_idx = if locality_override != NO_ADMIN {
        locality_override
    } else {
        parents[3]
    };
    let mut comps = TxgComponents {
        country: get_macro(parents[0]),
        region: get_macro(parents[1]),
        county: get_macro(parents[2]),
        locality: get_macro(loc_idx),
        ..TxgComponents::default()
    };
    comps.postcode = pick_postalcode(locals, lat, lon);
    comps.neighbourhood = pick_neighbourhood(locals, lat, lon, comps.locality.is_some()).or_else(
        || {
            // Fall back to pack-time sublocality (slot 4) when non-LGA and distinct from locality.
            let sub = get_macro(parents[4])?;
            if is_lga_council_name(&sub) {
                return None;
            }
            if comps
                .locality
                .as_deref()
                .is_some_and(|loc| loc.eq_ignore_ascii_case(&sub))
            {
                return None;
            }
            Some(sub)
        },
    );
    comps.sync_country_code();
    comps
}

/// Minimum distance in meters from `(lat, lon)` to any exterior ring edge of `geom`,
/// bbox-pruned by `pad_deg`.
fn geom_edge_dist_m(geom: &Geometry<f64>, lat: f64, lon: f64, pad_deg: f64) -> f64 {
    let mut best = f64::INFINITY;
    let check_poly = |p: &geo::Polygon<f64>, best: &mut f64| {
        let Some(r) = p.bounding_rect() else {
            return;
        };
        if lat < r.min().y - pad_deg
            || lat > r.max().y + pad_deg
            || lon < r.min().x - pad_deg * 1.5
            || lon > r.max().x + pad_deg * 1.5
        {
            return;
        }
        let coords = &p.exterior().0;
        if coords.len() < 2 {
            return;
        }
        for w in coords.windows(2) {
            let (_, _, d) = project_point_to_seg((lat, lon), (w[0].y, w[0].x), (w[1].y, w[1].x));
            if d < *best {
                *best = d;
            }
        }
    };
    match geom {
        Geometry::Polygon(p) => check_poly(p, &mut best),
        Geometry::MultiPolygon(mp) => {
            for p in &mp.0 {
                check_poly(p, &mut best);
            }
        }
        _ => {}
    }
    best
}

/// Exact PIP fallback for raw coordinate reverse-geocoding (wilderness / ocean points with no
/// nearby street or entity), with coastal/island border-sliver recovery for country and region.
pub(super) fn resolve_txg_admin_for_point(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
) -> TxgComponents {
    let pick_exact_admin = |layer: u8| -> Option<&TxgAdmin> {
        macros
            .iter()
            .filter(|a| a.layer == layer)
            .filter_map(|a| {
                let g = a.geometry.as_ref()?;
                geom_contains_point(g, lat, lon).then(|| (geom_bbox_area(g), a))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, a)| a)
    };
    let pick_sliver_admin = |layer: u8, max_m: f64| -> Option<&TxgAdmin> {
        let pad_deg = (max_m / 111_000.0) + 0.002;
        macros
            .iter()
            .filter(|a| a.layer == layer)
            .filter_map(|a| {
                let g = a.geometry.as_ref()?;
                let d = geom_edge_dist_m(g, lat, lon, pad_deg);
                (d <= max_m).then_some((d, a))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, a)| a)
    };
    let loc_adm = pick_exact_admin(LAYER_LOCALITY);
    let cnty_adm = pick_exact_admin(LAYER_COUNTY);
    let exact_region = pick_exact_admin(LAYER_REGION);
    let ctry_adm = pick_exact_admin(LAYER_COUNTRY)
        .or_else(|| {
            [exact_region, cnty_adm, loc_adm].into_iter().flatten().find_map(|sub| {
                macros.iter().filter(|a| a.layer == LAYER_COUNTRY)
                    .filter_map(|a| {
                        let g = a.geometry.as_ref()?;
                        geom_contains_point(g, sub.lat, sub.lon).then(|| (geom_bbox_area(g), a))
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, a)| a)
            })
        })
        .or_else(|| pick_sliver_admin(LAYER_COUNTRY, 2_500.0));
    let reg_adm = exact_region.or_else(|| {
        pick_sliver_admin(LAYER_REGION, 500.0).filter(|reg| {
            ctry_adm.and_then(|a| a.geometry.as_ref())
                .is_none_or(|g| geom_contains_point(g, reg.lat, reg.lon))
        })
    });
    let mut comps = TxgComponents {
        country: ctry_adm.map(|a| a.name.clone()),
        region: reg_adm.map(|a| a.name.clone()),
        county: cnty_adm.map(|a| a.name.clone()),
        locality: loc_adm.map(|a| a.name.clone()),
        ..TxgComponents::default()
    };
    comps.postcode = pick_postalcode(locals, lat, lon);
    comps.neighbourhood = pick_neighbourhood(locals, lat, lon, comps.locality.is_some());
    comps.sync_country_code();
    comps
}

/// Returns `true` if `shard_id` encodes multiple distinct ISO-2 territories (e.g. `tw_hk_mo`).
fn is_multi_territory_shard_id(shard_id: &str) -> bool {
    let parts: Vec<&str> = shard_id.split('_').collect();
    parts.len() >= 3
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_lowercase()))
}

/// Backfill `comps.country` (and `country_code`) when a coastal/island entity missed a simplified
/// country polygon in an unambiguous single-country shard.
///
/// Guards against cross-border false positives (e.g. Geneva inside `fr_east`, Windsor inside
/// `us_mi`, Hong Kong/Macao inside `tw_hk_mo`):
/// - Never runs if `comps.country` or `comps.country_code` is already known (preserves HK/MO/PR).
/// - Requires `macros` to contain **exactly 1** `LAYER_COUNTRY` entry with a known ISO-2 code.
/// - In routed mode (`router_shards = Some`), requires **every** shard whose bounding box covers
///   `(lat, lon)` to share that country's `<iso2>_` prefix and not be a multi-territory shard.
/// - In standalone single-shard mode (`router_shards = None`), requires `comps.region.is_some()`
///   (and a non-multi-territory `shard_id`) so cross-border overlap cities are never mislabeled.
pub(super) fn backfill_unambiguous_shard_country(
    comps: &mut TxgComponents,
    shard_id: &str,
    macros: &[TxgAdmin],
    router_shards: Option<&[ShardCatalogEntry]>,
    lat: f64,
    lon: f64,
) -> bool {
    if comps.country.is_some() || comps.country_code.is_some() {
        return false;
    }
    if !lat.is_finite() || !lon.is_finite() || is_multi_territory_shard_id(shard_id) {
        return false;
    }
    let mut sole_country: Option<&TxgAdmin> = None;
    for a in macros {
        if a.layer == LAYER_COUNTRY {
            if sole_country.is_some() {
                return false;
            }
            sole_country = Some(a);
        }
    }
    let Some(ctry) = sole_country else {
        return false;
    };
    let Some(cc) = crate::country_code::country_name_to_iso2(&ctry.name) else {
        return false;
    };
    let cc_prefix = format!("{}_", cc.to_ascii_lowercase());
    if !shard_id.is_empty() && !shard_id.starts_with(&cc_prefix) {
        return false;
    }
    match router_shards {
        Some(shards) => {
            let mut saw_any = false;
            for sd in shards {
                if lat >= sd.min_lat
                    && lat <= sd.max_lat
                    && lon >= sd.min_lon
                    && lon <= sd.max_lon
                {
                    saw_any = true;
                    if !sd.shard_id.starts_with(&cc_prefix)
                        || is_multi_territory_shard_id(&sd.shard_id)
                    {
                        return false;
                    }
                }
            }
            if !saw_any {
                return false;
            }
        }
        None => {
            if comps.region.is_none() {
                return false;
            }
        }
    }
    comps.country = Some(ctry.name.clone());
    comps.sync_country_code();
    true
}

/// Only infer from the actual IDs of decoded entities. Once ranking has
/// discarded IDs, recover a slot only if the whole shard has one such admin.
pub(super) fn backfill_shard_hits<'a>(
    hits: &mut [TxgHit],
    shard_id: &str,
    macros: &std::sync::Arc<Vec<TxgAdmin>>,
    entities: impl Iterator<Item = &'a TxgEntity>,
    router_shards: Option<&[ShardCatalogEntry]>,
    cache: &mut super::cache::TxgCache,
) {
    let mut index = None;
    let mut rows = entities.map(|e| e.parent_admins);
    for h in hits {
        if h.shard_id != shard_id || matches!(h.layer.as_str(), "country" | "direct") {
            continue;
        }
        let Some(c) = h.components.as_mut() else { continue };
        if c.region.is_some() && c.country.is_some() {
            continue;
        }
        let mut changed = false;
        if c.region.is_some() || c.county.is_some() || c.locality.is_some() {
            let (names, parents) = index.get_or_insert_with(|| {
                (cache.get_or_build_macro_index(macros), crate::hierarchy::ParentIndex::new(&mut rows))
            });
            let unique = |layer: u8, name: Option<&str>| -> Option<u32> {
                let ids = names.exact.get(&normalize_attribute(name?))?;
                let mut matches = ids.iter().filter(|&&i| macros[i].layer == layer);
                let first = *matches.next()?;
                matches.next().is_none().then_some(first as u32)
            };
            let mut row = [
                unique(LAYER_COUNTRY, c.country.as_deref()).unwrap_or(NO_ADMIN),
                unique(LAYER_REGION, c.region.as_deref()).unwrap_or(NO_ADMIN),
                unique(LAYER_COUNTY, c.county.as_deref()).unwrap_or(NO_ADMIN),
                unique(LAYER_LOCALITY, c.locality.as_deref()).unwrap_or(NO_ADMIN),
                NO_ADMIN,
            ];
            parents.repair(&mut row);
            let name = |id: u32| macros.get(id as usize).map(|a| a.name.as_str());
            let inferred = name(row[0]);
            let compatible = if let Some(cc) = c.country_code.as_deref() {
                inferred.and_then(crate::country_name_to_iso2) == Some(cc)
            } else {
                c.country.is_none() || c.country.as_deref() == inferred
            };
            if compatible {
                if c.country.is_none() && c.country_code.is_none() && inferred.is_some() {
                    c.country = inferred.map(str::to_owned);
                    c.sync_country_code();
                    changed = true;
                }
                if c.region.is_none() && h.layer != "region" && name(row[1]).is_some() {
                    c.region = name(row[1]).map(str::to_owned);
                    c.sync_country_code();
                    changed = true;
                }
            }
        }
        changed |= backfill_unambiguous_shard_country(c, shard_id, macros, router_shards, h.lat, h.lon);
        if changed {
            h.label = format_address_label(&h.name, c);
        }
    }
}

fn pick_postalcode(locals: &[TxgAdmin], lat: f64, lon: f64) -> Option<String> {
    let mut best: Option<(bool, f64, f64, &TxgAdmin)> = None;
    for a in locals.iter().filter(|a| a.layer == LAYER_POSTALCODE) {
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        let (contains, area) = match a.geometry.as_ref() {
            Some(g) if d <= 30_000.0 => {
                let area = geom_bbox_area(g);
                if area <= 0.45 && geom_contains_point(g, lat, lon) {
                    (true, area)
                } else {
                    (false, area)
                }
            }
            _ => (false, f64::INFINITY),
        };
        if !contains && d > 1_200.0 {
            continue;
        }
        let better = match best {
            None => true,
            Some((pc, parea, pd, _)) => {
                (contains && !pc)
                    || (contains == pc
                        && ((contains && area < parea * 0.5)
                            || (!(contains && parea < area * 0.5) && d < pd)))
            }
        };
        if better {
            best = Some((contains, area, d, a));
        }
    }
    best.map(|(_, _, _, pc)| pc.name.clone())
}

fn pick_neighbourhood(locals: &[TxgAdmin], lat: f64, lon: f64, has_locality: bool) -> Option<String> {
    let mut best: Option<(bool, f64, &TxgAdmin)> = None;
    for a in locals
        .iter()
        .filter(|a| matches!(a.layer, LAYER_NEIGHBOURHOOD | LAYER_MACROHOOD))
    {
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        if !contains && (a.geometry.is_some() || (d > 400.0 && has_locality)) {
            continue;
        }
        if best.is_none_or(|(pc, pd, _)| (contains && !pc) || (contains == pc && d < pd)) {
            best = Some((contains, d, a));
        }
    }
    best.map(|(_, _, nb)| nb.name.clone())
}

pub(crate) fn is_lga_council_name(raw: &str) -> bool {
    let low = raw.trim().to_ascii_lowercase();
    low.starts_with("city of ")
        || low.starts_with("town of ")
        || low.starts_with("shire of ")
        || low.starts_with("municipality of ")
        || low.starts_with("london borough of ")
        || low.starts_with("royal borough of ")
        || low.ends_with(" council")
        || low.ends_with(" shire")
}

pub(crate) fn strip_lga_wrapper(norm: &str) -> &str {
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
    for suf in [
        " city council",
        " shire council",
        " regional council",
        " council",
    ] {
        if let Some(rest) = norm.strip_suffix(suf) {
            return rest.trim();
        }
    }
    norm
}

fn find_locality_poly<'a>(
    si: usize,
    e: &TxgEntity,
    e_norm: &str,
    macro_poly_by_idx: &'a HashMap<(usize, u32), TxgAdmin>,
) -> Option<&'a Geometry<f64>> {
    let pidx = e.parent_admins[3];
    if pidx != NO_ADMIN {
        if let Some(a) = macro_poly_by_idx.get(&(si, pidx)) {
            if a.layer == LAYER_LOCALITY && normalize_attribute(&a.name) == e_norm {
                if let Some(ref g) = a.geometry {
                    return Some(g);
                }
            }
        }
    }
    macro_poly_by_idx
        .iter()
        .filter(|((s, _), a)| {
            *s == si
                && a.layer == LAYER_LOCALITY
                && a.geometry.is_some()
                && normalize_attribute(&a.name) == e_norm
        })
        .min_by(|(_, a), (_, b)| {
            haversine_meters(e.lat, e.lon, a.lat, a.lon)
                .total_cmp(&haversine_meters(e.lat, e.lon, b.lat, b.lon))
        })
        .and_then(|(_, a)| {
            (haversine_meters(e.lat, e.lon, a.lat, a.lon) <= 30_000.0)
                .then_some(a.geometry.as_ref())
                .flatten()
        })
}

/// Fill missing component slots from spatially relevant matched admin entities, and promote a
/// matched major metro (`London`, `東京都`, `Brisbane`, `Sydney`) over an LGA wrapper or enclosed
/// sub-locality (`Camden Town`, `渋谷区`) without overwriting independent or distant cities.
pub(super) fn enrich_components_from_matched(
    comps: &mut TxgComponents,
    matched: &[&TxgEntity],
    si: usize,
    macros: &[TxgAdmin],
    macro_poly_by_idx: &HashMap<(usize, u32), TxgAdmin>,
    cur_loc_idx: u32,
    (lat, lon): (f64, f64),
) {
    let cur_county_norm = comps
        .county
        .as_deref()
        .map(normalize_attribute)
        .filter(|s| !s.is_empty());
    let cur_loc_pop = (cur_loc_idx != NO_ADMIN)
        .then(|| macros.get(cur_loc_idx as usize).map(TxgAdmin::popularity))
        .flatten()
        .unwrap_or(0.0);
    for e in matched {
        match e.layer {
            LAYER_LOCALITY => {
                let e_norm = normalize_attribute(&e.name);
                if e_norm.is_empty() {
                    continue;
                }
                let dist_m = haversine_meters(lat, lon, e.lat, e.lon);
                let boundary = find_locality_poly(si, e, &e_norm, macro_poly_by_idx);
                let spatially_in_e = match boundary {
                    Some(g) => geom_contains_point(g, lat, lon),
                    None => dist_m <= 35_000.0,
                };
                if comps.locality.is_none() {
                    if spatially_in_e {
                        comps.locality = Some(e.name.clone());
                    }
                } else if let Some(ref cur_loc) = comps.locality {
                    let cur_norm = normalize_attribute(cur_loc);
                    if cur_norm != e_norm {
                        let cur_is_lga = is_lga_council_name(cur_loc);
                        let e_is_lga = is_lga_council_name(&e.name);
                        let cur_is_city_county =
                            cur_county_norm.as_deref() == Some(cur_norm.as_str());
                        let e_county_norm = (e.parent_admins[2] != NO_ADMIN)
                            .then(|| {
                                macros
                                    .get(e.parent_admins[2] as usize)
                                    .map(|ec| normalize_attribute(&ec.name))
                            })
                            .flatten()
                            .filter(|s| !s.is_empty());
                        let different_county = match (e_county_norm.as_deref(), cur_county_norm.as_deref()) {
                            (Some(ec), Some(cc)) => ec != cc,
                            (Some(_), None) => cur_loc_pop >= 0.72 && e.popularity() < 0.88,
                            _ => false,
                        };
                        let smaller_than_cur = e.popularity() + 0.01 < cur_loc_pop;
                        let promote_metro = (!e_is_lga
                            && cur_is_lga
                            && (spatially_in_e
                                || (boundary.is_none() && strip_lga_wrapper(&cur_norm) == e_norm && dist_m <= 40_000.0)))
                            || (!e_is_lga
                                && !cur_is_city_county
                                && !different_county
                                && !smaller_than_cur
                                && e.popularity() >= 0.72
                                && spatially_in_e);
                        if promote_metro {
                            if comps.neighbourhood.is_none() && !cur_is_lga {
                                comps.neighbourhood = Some(cur_loc.clone());
                            }
                            comps.locality = Some(e.name.clone());
                        }
                    }
                }
            }
            LAYER_POSTALCODE
                if comps.postcode.is_none() && haversine_meters(lat, lon, e.lat, e.lon) <= 15_000.0 =>
            {
                comps.postcode = Some(e.name.clone());
            }
            LAYER_REGION if comps.region.is_none() => comps.region = Some(e.name.clone()),
            LAYER_COUNTRY if comps.country.is_none() => comps.country = Some(e.name.clone()),
            _ => {}
        }
    }
    comps.sync_country_code();
}

pub(super) fn format_address_label(base: &str, c: &TxgComponents) -> String {
    let mut parts = vec![base.to_string()];
    let contains_equiv = |list: &[String], val: &str| -> bool {
        let vn = normalize_attribute(val);
        if vn.is_empty() {
            return true;
        }
        let sv = strip_lga_wrapper(&vn);
        list.iter().any(|p| {
            if p.eq_ignore_ascii_case(val) {
                return true;
            }
            let pn = normalize_attribute(p);
            pn == vn || (!sv.is_empty() && (pn == sv || strip_lga_wrapper(&pn) == sv))
        })
    };
    // Prefer true suburb/neighbourhood over regional LGA wrappers (`City of Brisbane`, `City of Westminster`).
    let loc_is_lga = c.locality.as_deref().is_some_and(is_lga_council_name);
    let primary_loc: Option<&String> = match (c.locality.as_ref(), c.neighbourhood.as_ref()) {
        (Some(_), Some(nb)) if loc_is_lga => Some(nb),
        (Some(loc), _) => Some(loc),
        (None, Some(nb)) => Some(nb),
        (None, None) => c.county.as_ref(),
    };
    let mut seq: Vec<Option<&String>> = vec![primary_loc];
    // Preserve sub-locality/neighbourhood alongside a promoted metro (e.g. `Camden Town, London`)
    // or fallback county when locality was LGA-wrapped.
    if let (Some(loc), Some(nb)) = (c.locality.as_ref(), c.neighbourhood.as_ref()) {
        if loc_is_lga {
            seq.push(Some(loc));
        } else if !contains_equiv(&parts, nb) {
            // Keep sub-locality right before metro only when locality != neighbourhood.
            seq.insert(0, Some(nb));
        }
    }
    seq.push(c.postcode.as_ref());
    seq.push(c.region.as_ref());
    if c.region.is_none() {
        seq.push(c.country.as_ref());
    }
    for val in seq.into_iter().flatten() {
        if !contains_equiv(&parts, val) {
            parts.push(val.clone());
        }
    }
    parts.join(", ")
}

pub(super) fn format_postal_lines(c: &TxgComponents, fallback_name: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line1 = String::new();
    if let Some(ref hn) = c.housenumber {
        line1.push_str(hn);
    }
    if let Some(ref st) = c.street {
        if !line1.is_empty() {
            line1.push(' ');
        }
        line1.push_str(st);
    }
    if let Some(ref u) = c.unit {
        if !line1.is_empty() {
            line1.push(' ');
        }
        line1.push_str(u);
    }
    if line1.is_empty() && !fallback_name.is_empty() {
        line1.push_str(fallback_name);
    }
    if !line1.is_empty() {
        lines.push(line1);
    }
    let mut line2_parts = Vec::new();
    if let Some(ref loc) = c.locality {
        line2_parts.push(loc.clone());
    }
    if let Some(ref reg) = c.region {
        line2_parts.push(reg.clone());
    }
    if let Some(ref pc) = c.postcode {
        line2_parts.push(pc.clone());
    }
    if !line2_parts.is_empty() {
        lines.push(line2_parts.join(", "));
    }
    if let Some(ref co) = c.country {
        lines.push(co.clone());
    }
    lines
}

/// Project `(lat, lon)` orthogonally onto segment `a -> b`, returning `(proj_lat, proj_lon, dist_m)`.
pub(super) fn project_point_to_seg(
    p: (f64, f64),
    a: (f64, f64),
    b: (f64, f64),
) -> (f64, f64, f64) {
    let cos_lat = p.0.to_radians().cos().abs().max(0.2);
    let dx = (b.1 - a.1) * cos_lat;
    let dy = b.0 - a.0;
    let denom = dx * dx + dy * dy;
    let t = if denom > 1e-18 {
        (((p.1 - a.1) * cos_lat * dx + (p.0 - a.0) * dy) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cla = a.0 + t * (b.0 - a.0);
    let clo = a.1 + t * (b.1 - a.1);
    (cla, clo, haversine_meters(p.0, p.1, cla, clo))
}

pub(super) fn entity_closest_point_and_dist_m(lat: f64, lon: f64, e: &TxgEntity) -> (f64, f64, f64) {
    let mut best_d = f64::INFINITY;
    let mut best_pt = (e.lat, e.lon);
    for seg in e.polyline_segments() {
        if seg.len() < 2 {
            continue;
        }
        for w in seg.windows(2) {
            let (pla, plo, d) = project_point_to_seg((lat, lon), w[0], w[1]);
            if d < best_d {
                best_d = d;
                best_pt = (pla, plo);
            }
        }
    }
    if best_d.is_finite() {
        (best_pt.0, best_pt.1, best_d)
    } else {
        (e.lat, e.lon, haversine_meters(lat, lon, e.lat, e.lon))
    }
}

/// Closest projected point and distance in meters from `(lat, lon)` across a pool of street segments.
/// When `include_centroids` is false, segments without a polyline are ignored.
pub(super) fn closest_point_on_segs(
    lat: f64,
    lon: f64,
    segs: &[&TxgEntity],
    include_centroids: bool,
) -> Option<(f64, (f64, f64))> {
    let mut best: Option<(f64, (f64, f64))> = None;
    for st in segs {
        if !include_centroids && st.polyline.is_empty() {
            continue;
        }
        let (pla, plo, d) = entity_closest_point_and_dist_m(lat, lon, st);
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, (pla, plo)));
        }
    }
    best
}

/// Minimum distance in meters from `(lat, lon)` to any segment polyline (or centroid) in `segs`.
pub(super) fn min_dist_to_street_segs(lat: f64, lon: f64, segs: &[&TxgEntity]) -> f64 {
    closest_point_on_segs(lat, lon, segs, true)
        .map(|(d, _)| d)
        .unwrap_or(f64::INFINITY)
}

pub(super) fn geom_contains_point(geom: &Geometry<f64>, lat: f64, lon: f64) -> bool {
    let pt = Point::new(lon, lat);
    match geom {
        Geometry::Polygon(p) => p.contains(&pt),
        Geometry::MultiPolygon(mp) => mp.contains(&pt),
        _ => false,
    }
}

pub(super) fn geom_bbox_area(geom: &Geometry<f64>) -> f64 {
    geom.bounding_rect()
        .map(|r| (r.max().x - r.min().x).abs() * (r.max().y - r.min().y).abs())
        .unwrap_or(f64::INFINITY)
}

/// Extract a valid MapLibre-friendly bounding box `[min_lat, min_lon, max_lat, max_lon]` from a
/// geometry, skipping degenerate points and antimeridian-spanning polygons (`dlon >= 170°`).
pub(super) fn admin_geom_bbox(geom: &Geometry<f64>) -> Option<[f64; 4]> {
    let r = geom.bounding_rect()?;
    let min_lat = r.min().y;
    let min_lon = r.min().x;
    let max_lat = r.max().y;
    let max_lon = r.max().x;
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
}

/// Find the precomputed polygon bounding box and compact GeoJSON boundary for an admin/container
/// entity (`country`, `region`, `county`, `locality`, `macrohood`, `neighbourhood`, `postalcode`)
/// from the already-loaded `macros` / `locals` admin tables.
pub(super) fn find_admin_bounds(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    primary: &TxgEntity,
) -> (Option<[f64; 4]>, Option<serde_json::Value>) {
    let pool = match primary.layer {
        LAYER_COUNTRY..=LAYER_LOCALITY => macros,
        LAYER_MACROHOOD | LAYER_NEIGHBOURHOOD | LAYER_POSTALCODE => locals,
        _ => return (None, None),
    };
    if pool.is_empty() {
        return (None, None);
    }
    // Fast-path: check precomputed parent slot for macro admins (`country..=locality`) before any scan.
    let mut p_norm_cache: Option<String> = None;
    if (primary.layer as usize) < 4 {
        let idx = primary.parent_admins[primary.layer as usize];
        if idx != NO_ADMIN {
            if let Some(a) = macros.get(idx as usize) {
                if a.layer == primary.layer {
                    if let Some(g) = a.geometry.as_ref() {
                        let p_norm = p_norm_cache
                            .get_or_insert_with(|| normalize_attribute(&primary.name))
                            .as_str();
                        if normalize_attribute(&a.name) == p_norm {
                            let bb = admin_geom_bbox(g);
                            let gj = geometry_to_compact_geojson(g, 16);
                            if bb.is_some() || gj.is_some() {
                                return (bb, gj);
                            }
                        }
                    }
                }
            }
        }
    }
    // Check `a.geometry.is_some()` BEFORE calling `normalize_attribute(&a.name)` so `ADMIN_NAMES`
    // tables (where all geometries are `None`) finish in microseconds with zero NFKC allocations!
    let mut best: Option<(f64, Option<[f64; 4]>, Option<serde_json::Value>)> = None;
    for a in pool {
        if a.layer != primary.layer {
            continue;
        }
        let Some(g) = a.geometry.as_ref() else {
            continue;
        };
        let p_norm = p_norm_cache
            .get_or_insert_with(|| normalize_attribute(&primary.name))
            .as_str();
        if normalize_attribute(&a.name) != p_norm {
            continue;
        }
        let bb = admin_geom_bbox(g);
        let gj = geometry_to_compact_geojson(g, 16);
        if bb.is_none() && gj.is_none() {
            continue;
        }
        let d = haversine_meters(primary.lat, primary.lon, a.lat, a.lon);
        if best.as_ref().is_none_or(|b| d < b.0) {
            best = Some((d, bb, gj));
        }
    }
    best.map(|(_, bb, gj)| (bb, gj)).unwrap_or((None, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_point_to_seg_handles_midpoint_endpoints_and_degenerate_seg() {
        // Midpoint projection onto horizontal segment
        let (la, lo, d) = project_point_to_seg((37.01, -122.05), (37.0, -122.1), (37.0, -122.0));
        assert!((la - 37.0).abs() < 1e-6);
        assert!((lo - -122.05).abs() < 1e-6);
        assert!(d > 1_000.0 && d < 1_200.0);

        // Clamp before start and after end
        let (la0, lo0, _) = project_point_to_seg((37.0, -122.5), (37.0, -122.1), (37.0, -122.0));
        assert!((la0 - 37.0).abs() < 1e-9 && (lo0 - -122.1).abs() < 1e-9);
        let (la1, lo1, _) = project_point_to_seg((37.0, -121.5), (37.0, -122.1), (37.0, -122.0));
        assert!((la1 - 37.0).abs() < 1e-9 && (lo1 - -122.0).abs() < 1e-9);

        // Zero-length degenerate segment does not produce NaN
        let (lad, lod, dd) = project_point_to_seg((37.01, -122.0), (37.0, -122.0), (37.0, -122.0));
        assert!(lad.is_finite() && lod.is_finite() && dd.is_finite());
        assert!((lad - 37.0).abs() < 1e-9);
    }

    #[test]
    fn components_clamp_to_layer_clears_finer_hierarchy_fields() {
        let full = || TxgComponents {
            country: Some("United States".into()),
            region: Some("California".into()),
            county: Some("San Francisco County".into()),
            locality: Some("San Francisco".into()),
            postcode: Some("94107".into()),
            neighbourhood: Some("SoMa".into()),
            ..TxgComponents::default()
        };

        let mut c = full();
        c.clamp_to_layer(LAYER_COUNTRY, "France".into());
        assert_eq!(c.country.as_deref(), Some("France"));
        assert!(c.region.is_none() && c.county.is_none() && c.locality.is_none() && c.postcode.is_none() && c.neighbourhood.is_none());

        let mut r = full();
        r.clamp_to_layer(LAYER_REGION, "Oregon".into());
        assert_eq!(r.country.as_deref(), Some("United States"));
        assert_eq!(r.region.as_deref(), Some("Oregon"));
        assert!(r.county.is_none() && r.locality.is_none() && r.postcode.is_none() && r.neighbourhood.is_none());

        let mut l = full();
        l.clamp_to_layer(LAYER_LOCALITY, "Oakland".into());
        assert_eq!(l.locality.as_deref(), Some("Oakland"));
        assert_eq!(l.county.as_deref(), Some("San Francisco County"));
        assert!(l.postcode.is_none() && l.neighbourhood.is_none());

        let mut pc = full();
        pc.clamp_to_layer(LAYER_POSTALCODE, "94110".into());
        assert_eq!(pc.postcode.as_deref(), Some("94110"));
        assert_eq!(pc.locality.as_deref(), Some("San Francisco"));
    }

    #[test]
    fn components_merge_missing_from_only_fills_empty_slots() {
        let mut dst = TxgComponents {
            locality: Some("New York".into()),
            postcode: Some("10001".into()),
            ..TxgComponents::default()
        };
        let src = TxgComponents {
            country: Some("United States".into()),
            region: Some("New York".into()),
            locality: Some("Hoboken".into()),
            postcode: Some("07030".into()),
            ..TxgComponents::default()
        };
        assert!(dst.merge_missing_from(&src));
        assert_eq!(dst.country.as_deref(), Some("United States"));
        assert_eq!(dst.region.as_deref(), Some("New York"));
        assert_eq!(dst.locality.as_deref(), Some("New York"));
        assert_eq!(dst.postcode.as_deref(), Some("10001"));
        assert!(!dst.merge_missing_from(&src));
    }

    #[test]
    fn enrich_components_protects_independent_and_distant_cities() {
        let mk_box = |min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64| {
            Geometry::Polygon(geo::Polygon::new(
                geo::LineString::from(vec![
                    (min_lon, min_lat),
                    (max_lon, min_lat),
                    (max_lon, max_lat),
                    (min_lon, max_lat),
                    (min_lon, min_lat),
                ]),
                vec![],
            ))
        };
        let macros = vec![TxgAdmin {
            s2_cell: 0,
            layer: LAYER_COUNTY,
            pop_q8: 180,
            lat: 46.81,
            lon: -71.21,
            name: "Agglomération de Québec".into(),
            geometry: None,
        }];
        let mut macro_polys: HashMap<(usize, u32), TxgAdmin> = HashMap::new();
        // Québec City north shore box (excludes Lévis south of 46.79)
        macro_polys.insert(
            (0, 1),
            TxgAdmin {
                s2_cell: 0,
                layer: LAYER_LOCALITY,
                pop_q8: 220,
                lat: 46.8137,
                lon: -71.2084,
                name: "Québec".into(),
                geometry: Some(mk_box(46.795, -71.35, 46.95, -71.13)),
            },
        );
        // Lévis south shore box (excludes Québec City north of 46.79)
        macro_polys.insert(
            (0, 2),
            TxgAdmin {
                s2_cell: 0,
                layer: LAYER_LOCALITY,
                pop_q8: 195,
                lat: 46.7604,
                lon: -71.2317,
                name: "Lévis".into(),
                geometry: Some(mk_box(46.60, -71.40, 46.79, -71.00)),
            },
        );
        // Greater Sydney wide polygon (> 45 km across)
        macro_polys.insert(
            (0, 3),
            TxgAdmin {
                s2_cell: 0,
                layer: LAYER_LOCALITY,
                pop_q8: 230,
                lat: -33.8688,
                lon: 151.2093,
                name: "Sydney".into(),
                geometry: Some(mk_box(-34.29, 150.29, -33.37, 151.32)),
            },
        );
        let mk_ent = |name: &str, lat: f64, lon: f64, pop_q8: u8, county_idx: u32, loc_idx: u32| TxgEntity {
            hilbert_id: 1,
            s2_cell: 0,
            layer: LAYER_LOCALITY,
            source: 2,
            pop_q8,
            category_bits: 0,
            flags: 0,
            lat,
            lon,
            name: name.into(),
            parent_admins: [NO_ADMIN, NO_ADMIN, county_idx, loc_idx, NO_ADMIN],
            polyline: vec![],
            polyline_breaks: vec![],
        };
        let quebec = mk_ent("Québec", 46.8137, -71.2084, 220, 0, 1);
        let levis = mk_ent("Lévis", 46.7604, -71.2317, 195, NO_ADMIN, 2);
        let sydney = mk_ent("Sydney", -33.8688, 151.2093, 230, NO_ADMIN, 3);
        let london = mk_ent("London", 51.5074, -0.1278, 245, NO_ADMIN, NO_ADMIN);
        let brisbane = mk_ent("Brisbane", -27.4698, 153.0251, 215, NO_ADMIN, NO_ADMIN);

        // 1. Québec must NOT overwrite Lévis (outside Québec polygon)
        let mut c_levis = TxgComponents {
            locality: Some("Lévis".into()),
            region: Some("Québec".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_levis, &[&quebec], 0, &macros, &macro_polys, NO_ADMIN, (46.7604, -71.2317));
        assert_eq!(c_levis.locality.as_deref(), Some("Lévis"));
        assert!(c_levis.neighbourhood.is_none());

        // 2. Québec must NOT overwrite distant Trois-Rivières (outside Québec polygon)
        let mut c_tr = TxgComponents {
            locality: Some("Trois-Rivières".into()),
            region: Some("Québec".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_tr, &[&quebec], 0, &macros, &macro_polys, NO_ADMIN, (46.3401, -72.5477));
        assert_eq!(c_tr.locality.as_deref(), Some("Trois-Rivières"));
        assert!(c_tr.neighbourhood.is_none());

        // 3. Lévis must NOT overwrite Québec City (outside Lévis polygon)
        let mut c_qc = TxgComponents {
            county: Some("Agglomération de Québec".into()),
            locality: Some("Québec".into()),
            region: Some("Québec".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_qc, &[&levis], 0, &macros, &macro_polys, NO_ADMIN, (46.8118, -71.2197));
        assert_eq!(c_qc.locality.as_deref(), Some("Québec"));
        assert!(c_qc.neighbourhood.is_none());

        // 4. Greater Sydney STILL promotes over an outer suburb 50 km from CBD inside Sydney polygon
        let mut c_penrith = TxgComponents {
            locality: Some("Penrith".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_penrith, &[&sydney], 0, &macros, &macro_polys, NO_ADMIN, (-33.7510, 150.6942));
        assert_eq!(c_penrith.locality.as_deref(), Some("Sydney"));
        assert_eq!(c_penrith.neighbourhood.as_deref(), Some("Penrith"));

        // 5. Point-only megacity London STILL promotes over nearby sub-locality Camden Town
        let mut c_camden = TxgComponents {
            locality: Some("Camden Town".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_camden, &[&london], 0, &macros, &macro_polys, NO_ADMIN, (51.5390, -0.1426));
        assert_eq!(c_camden.locality.as_deref(), Some("London"));
        assert_eq!(c_camden.neighbourhood.as_deref(), Some("Camden Town"));

        // 6. Brisbane STILL promotes over LGA wrapper "City of Brisbane"
        let mut c_bris = TxgComponents {
            locality: Some("City of Brisbane".into()),
            ..TxgComponents::default()
        };
        enrich_components_from_matched(&mut c_bris, &[&brisbane], 0, &macros, &macro_polys, NO_ADMIN, (-27.4705, 153.0260));
        assert_eq!(c_bris.locality.as_deref(), Some("Brisbane"));
        assert!(c_bris.neighbourhood.is_none());
    }

    #[test]
    fn backfill_unambiguous_shard_country_fixes_coastal_us_and_guards_borders() {
        let mk_shard = |id: &str, min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64| {
            ShardCatalogEntry {
                shard_id: id.into(),
                rel_path: format!("shards/{id}.txg"),
                min_lat,
                min_lon,
                max_lat,
                max_lon,
                entity_count: 100,
                address_count: 100,
                shard_root_end: 1024,
            }
        };
        let router_shards = vec![
            mk_shard("us_nj", 38.9, -75.6, 41.4, -73.8),
            mk_shard("us_ny", 40.4, -79.8, 45.0, -71.8),
            mk_shard("fr_east", 44.0, 4.0, 49.0, 8.3),
            mk_shard("ch_li", 45.8, 5.9, 47.9, 10.5),
            mk_shard("tw_hk_mo", 21.8, 113.4, 25.4, 122.1),
        ];
        let us_macros = vec![TxgAdmin {
            s2_cell: 0,
            layer: LAYER_COUNTRY,
            pop_q8: 250,
            lat: 39.78,
            lon: -100.44,
            name: "United States".into(),
            geometry: None,
        }];
        let fr_macros = vec![TxgAdmin {
            s2_cell: 0,
            layer: LAYER_COUNTRY,
            pop_q8: 245,
            lat: 46.6,
            lon: 2.2,
            name: "France".into(),
            geometry: None,
        }];
        let tw_macros = vec![TxgAdmin {
            s2_cell: 0,
            layer: LAYER_COUNTRY,
            pop_q8: 220,
            lat: 23.7,
            lon: 121.0,
            name: "臺灣".into(),
            geometry: None,
        }];

        // 1. Manhattan (us_nj + us_ny overlap): both shards start with `us_` -> filled!
        let mut nyc = TxgComponents {
            county: Some("New York County".into()),
            locality: Some("New York".into()),
            ..TxgComponents::default()
        };
        assert!(backfill_unambiguous_shard_country(
            &mut nyc,
            "us_nj",
            &us_macros,
            Some(&router_shards),
            40.779044,
            -73.947528,
        ));
        assert_eq!(nyc.country.as_deref(), Some("United States"));
        assert_eq!(nyc.country_code.as_deref(), Some("US"));

        // 2. Geneva inside fr_east: ch_li also covers (46.2, 6.15) -> MUST NOT label France!
        let mut geneva = TxgComponents {
            locality: Some("Geneva".into()),
            ..TxgComponents::default()
        };
        assert!(!backfill_unambiguous_shard_country(
            &mut geneva,
            "fr_east",
            &fr_macros,
            Some(&router_shards),
            46.20,
            6.15,
        ));
        assert!(geneva.country.is_none());

        // 3. Hong Kong inside tw_hk_mo: multi-territory shard -> MUST NOT label Taiwan!
        let mut hk = TxgComponents {
            locality: Some("Hong Kong".into()),
            ..TxgComponents::default()
        };
        hk.sync_country_code();
        assert_eq!(hk.country_code.as_deref(), Some("HK"));
        assert!(!backfill_unambiguous_shard_country(
            &mut hk,
            "tw_hk_mo",
            &tw_macros,
            Some(&router_shards),
            22.28,
            114.17,
        ));
        assert!(hk.country.is_none());
        assert_eq!(hk.country_code.as_deref(), Some("HK"));
    }
}
