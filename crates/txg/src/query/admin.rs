//! Admin hierarchy resolution (TXG v2 O(1) precomputed full-res parents + exact PIP point fallback),
//! label formatting, and geometry helpers.

use geo::{BoundingRect, Contains, Coord, Geometry, LineString, Point};
use texspace_spatial::{geometry_to_compact_geojson, haversine_meters};
use texspace_text::normalize_attribute;

use crate::codec::NO_ADMIN;
use crate::format::*;
use super::types::*;

/// O(1) TXG v2 admin hierarchy lookup using build-time full-resolution PIP parent indices on
/// `TxgEntity` + optional cross-border rooftop `locality_override` on `TxgAddr`.
pub(super) fn resolve_txg_admin_for_entity(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
    parents: [u32; 4],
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
    comps.neighbourhood = pick_neighbourhood(locals, lat, lon, comps.locality.is_some());
    comps
}

/// Exact PIP fallback for raw coordinate reverse-geocoding (wilderness / ocean points with no
/// nearby street or entity).
pub(super) fn resolve_txg_admin_for_point(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
) -> TxgComponents {
    let pick_exact = |layer: u8| -> Option<String> {
        macros
            .iter()
            .filter(|a| a.layer == layer)
            .filter_map(|a| {
                let g = a.geometry.as_ref()?;
                geom_contains_point(g, lat, lon).then(|| (geom_bbox_area(g), &a.name))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, name)| name.clone())
    };
    let mut comps = TxgComponents {
        country: pick_exact(LAYER_COUNTRY),
        region: pick_exact(LAYER_REGION),
        county: pick_exact(LAYER_COUNTY),
        locality: pick_exact(LAYER_LOCALITY),
        ..TxgComponents::default()
    };
    comps.postcode = pick_postalcode(locals, lat, lon);
    comps.neighbourhood = pick_neighbourhood(locals, lat, lon, comps.locality.is_some());
    comps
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

pub(super) fn is_lga_council_name(raw: &str) -> bool {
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

/// Fill missing component slots from matched admin entities, and promote a matched major metro
/// (`London`, `東京都`, `Brisbane`) over an LGA wrapper or small sub-locality (`Camden Town`, `渋谷区`).
pub(super) fn enrich_components_from_matched(comps: &mut TxgComponents, matched: &[&TxgEntity]) {
    for e in matched {
        match e.layer {
            LAYER_LOCALITY => {
                if comps.locality.is_none() {
                    comps.locality = Some(e.name.clone());
                } else if let Some(ref cur_loc) = comps.locality {
                    let cur_norm = normalize_attribute(cur_loc);
                    let e_norm = normalize_attribute(&e.name);
                    if !e_norm.is_empty() && cur_norm != e_norm {
                        let cur_is_lga = is_lga_council_name(cur_loc);
                        let e_is_lga = is_lga_council_name(&e.name);
                        let promote_metro = (!e_is_lga && cur_is_lga)
                            || (!e_is_lga && e.popularity() >= 0.72);
                        if promote_metro {
                            if comps.neighbourhood.is_none() && !cur_is_lga {
                                comps.neighbourhood = Some(cur_loc.clone());
                            }
                            comps.locality = Some(e.name.clone());
                        }
                    }
                }
            }
            LAYER_POSTALCODE if comps.postcode.is_none() => comps.postcode = Some(e.name.clone()),
            LAYER_REGION if comps.region.is_none() => comps.region = Some(e.name.clone()),
            LAYER_COUNTRY if comps.country.is_none() => comps.country = Some(e.name.clone()),
            _ => {}
        }
    }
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

pub(super) fn entity_dist_m(lat: f64, lon: f64, e: &TxgEntity) -> f64 {
    let mut best = f64::INFINITY;
    for seg in e.polyline_segments() {
        if seg.len() >= 2 {
            let ls = LineString::from(
                seg.iter()
                    .map(|&(la, lo)| Coord { x: lo, y: la })
                    .collect::<Vec<_>>(),
            );
            best = best.min(point_to_linestring_m(lat, lon, &ls));
        }
    }
    if best.is_finite() {
        best
    } else {
        haversine_meters(lat, lon, e.lat, e.lon)
    }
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

pub(super) fn point_to_linestring_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    if ls.0.len() < 2 {
        return ls
            .0
            .first()
            .map(|c| haversine_meters(lat, lon, c.y, c.x))
            .unwrap_or(f64::INFINITY);
    }
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let (a, b) = (w[0], w[1]);
        let dx = (b.x - a.x) * cos_lat;
        let dy = b.y - a.y;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a.x) * cos_lat * dx + (lat - a.y) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = haversine_meters(lat, lon, a.y + t * (b.y - a.y), a.x + t * (b.x - a.x));
        if d < best {
            best = d;
        }
    }
    best
}
