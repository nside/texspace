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

/// Fill any missing component slots from matched admin entities (never overrides precomputed parents).
pub(super) fn enrich_components_from_matched(comps: &mut TxgComponents, matched: &[&TxgEntity]) {
    for e in matched {
        match e.layer {
            LAYER_LOCALITY if comps.locality.is_none() => comps.locality = Some(e.name.clone()),
            LAYER_POSTALCODE if comps.postcode.is_none() => comps.postcode = Some(e.name.clone()),
            LAYER_REGION if comps.region.is_none() => comps.region = Some(e.name.clone()),
            LAYER_COUNTRY if comps.country.is_none() => comps.country = Some(e.name.clone()),
            _ => {}
        }
    }
}

pub(super) fn format_address_label(base: &str, c: &TxgComponents) -> String {
    let mut parts = vec![base.to_string()];
    let base_l = base.to_lowercase();
    for val in [
        c.locality.as_ref(),
        c.postcode.as_ref(),
        c.region.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let vl = val.to_lowercase();
        if !vl.is_empty()
            && vl != base_l
            && !parts.iter().any(|p| p.to_lowercase() == vl)
        {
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
    let p_norm = normalize_attribute(&primary.name);
    // Fast-path: check precomputed parent slot for macro admins (`country..=locality`).
    if (primary.layer as usize) < 4 {
        let idx = primary.parent_admins[primary.layer as usize];
        if idx != NO_ADMIN {
            if let Some(a) = macros.get(idx as usize) {
                if a.layer == primary.layer && normalize_attribute(&a.name) == p_norm {
                    if let Some(g) = a.geometry.as_ref() {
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
    pool.iter()
        .filter(|a| a.layer == primary.layer && normalize_attribute(&a.name) == p_norm)
        .filter_map(|a| {
            let g = a.geometry.as_ref()?;
            let bb = admin_geom_bbox(g);
            let gj = geometry_to_compact_geojson(g, 16);
            if bb.is_none() && gj.is_none() {
                return None;
            }
            let d = haversine_meters(primary.lat, primary.lon, a.lat, a.lon);
            Some((d, bb, gj))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, bb, gj)| (bb, gj))
        .unwrap_or((None, None))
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
