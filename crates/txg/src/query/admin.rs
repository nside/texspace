//! Boundary-respecting admin hierarchy resolution, label formatting, and geometry helpers.

use geo::{BoundingRect, Contains, Coord, Geometry, LineString, Point};
use texspace_spatial::haversine_meters;
use texspace_text::normalize_attribute;

use crate::format::*;
use super::types::*;

pub(super) fn resolve_txg_admin_hierarchy(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
) -> TxgComponents {
    resolve_txg_admin_hierarchy_inner(macros, locals, lat, lon, None).0
}

fn pick_macro_admin<'a>(macros: &'a [TxgAdmin], layer: u8, lat: f64, lon: f64) -> Option<(f64, &'a TxgAdmin)> {
    let mut best_exact: Option<(f64, &'a TxgAdmin)> = None;
    let mut best_sliver: Option<(f64, f64, &'a TxgAdmin)> = None;
    for a in macros.iter().filter(|a| a.layer == layer) {
        let Some(ref g) = a.geometry else {
            continue;
        };
        if geom_contains_point(g, lat, lon) {
            let area = geom_bbox_area(g);
            if best_exact.is_none_or(|(pa, _)| area < pa) {
                best_exact = Some((area, a));
            }
        } else if best_exact.is_none() {
            let em = point_to_poly_edge_m(lat, lon, g);
            if em <= POLYGON_BORDER_TOLERANCE_M {
                let area = geom_bbox_area(g);
                if best_sliver.is_none_or(|(pd, _, _)| em < pd) {
                    best_sliver = Some((em, area, a));
                }
            }
        }
    }
    best_exact.or_else(|| best_sliver.map(|(_, area, a)| (area, a)))
}

fn pick_postalcode<'a>(
    locals: &'a [TxgAdmin],
    lat: f64,
    lon: f64,
    addr_postcode: Option<&str>,
) -> (Option<&'a TxgAdmin>, Option<&'a TxgAdmin>) {
    let addr_pc_norm = addr_postcode.map(normalize_attribute).filter(|s| !s.is_empty());
    let mut hinted: Option<&'a TxgAdmin> = None;
    let mut best: Option<(bool, f64, &'a TxgAdmin)> = None;
    for a in locals.iter().filter(|a| a.layer == LAYER_POSTALCODE) {
        if hinted.is_none()
            && addr_pc_norm
                .as_deref()
                .is_some_and(|want| normalize_attribute(&a.name) == want)
        {
            hinted = Some(a);
        }
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        if !contains && d > 1_200.0 {
            continue;
        }
        if best.is_none_or(|(pc, pd, _)| (contains && !pc) || (contains == pc && d < pd)) {
            best = Some((contains, d, a));
        }
    }
    (best.map(|(_, _, p)| p), hinted)
}

fn pick_locality<'a>(
    macros: &'a [TxgAdmin],
    locals: &'a [TxgAdmin],
    lat: f64,
    lon: f64,
    county_pip: Option<(f64, &'a TxgAdmin)>,
    region_pip: Option<(f64, &'a TxgAdmin)>,
    pc_hint: Option<&'a TxgAdmin>,
) -> (Option<&'a TxgAdmin>, bool) {
    // Tiers: 0 = exact PIP (smallest area), 1 = polygon sliver <= 120 m,
    // 2 = simplified-polygon edge <= 1.5 km, 3 = point-only <= 20 km.
    let mut best_loc: Option<(u8, f64, &'a TxgAdmin)> = None;
    let mut fallbacks: Vec<(u8, f64, &'a TxgAdmin)> = Vec::new();
    for a in macros.iter().chain(locals.iter()).filter(|a| a.layer == LAYER_LOCALITY) {
        let (tier, metric) = if let Some(ref g) = a.geometry {
            if geom_contains_point(g, lat, lon) {
                (0u8, geom_bbox_area(g))
            } else {
                let em = point_to_poly_edge_m(lat, lon, g);
                if em <= POLYGON_BORDER_TOLERANCE_M {
                    (1u8, em)
                } else if em <= 1_500.0 {
                    (2u8, em)
                } else {
                    continue;
                }
            }
        } else {
            let dist = haversine_meters(lat, lon, a.lat, a.lon);
            if dist > 20_000.0 {
                continue;
            }
            (3u8, dist / (0.6 + a.popularity()))
        };
        if tier > 0 {
            fallbacks.push((tier, metric, a));
        }
        if best_loc.is_none_or(|(pt, pm, _)| tier < pt || (tier == pt && metric < pm)) {
            best_loc = Some((tier, metric, a));
        }
    }
    if let Some((0, _, a)) = best_loc {
        return (Some(a), true);
    }

    // 1. Consolidated city-county (County < 0.50 deg²) or city-state (Region < 1.50 deg²).
    for (_, enc) in [
        county_pip.filter(|(a, _)| *a < 0.50),
        region_pip.filter(|(a, _)| *a < 1.50),
    ]
    .into_iter()
    .flatten()
    {
        let en = normalize_attribute(&enc.name);
        if let Some(&(_, _, matched)) = fallbacks.iter().find(|(t, _, l)| {
            *t == 3
                && normalize_attribute(&l.name) == en
                && enc.geometry.as_ref().is_some_and(|g| {
                    geom_contains_point(g, l.lat, l.lon)
                        || point_to_poly_edge_m(l.lat, l.lon, g) <= 500.0
                })
        }) {
            return (Some(matched), true);
        }
    }

    // 2. Simplified-polygon gap tiebreak via postalcode centroid PIP.
    if let Some(pc) = pc_hint {
        let mut pc_loc: Option<(u8, f64, &'a TxgAdmin)> = None;
        for &(t, m, a) in &fallbacks {
            if t <= 2
                && a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, pc.lat, pc.lon))
                && pc_loc.is_none_or(|(pt, pm, _)| t < pt || (t == pt && m < pm))
            {
                pc_loc = Some((t, m, a));
            }
        }
        if let Some((_, _, a)) = pc_loc {
            return (Some(a), true);
        }
    }

    // 3. Cross-county guard on point-only fallbacks.
    if let Some((_, cty)) = county_pip {
        let mut best_in: Option<(u8, f64, &'a TxgAdmin)> = None;
        for &(t, m, a) in &fallbacks {
            let ok = t <= 2
                || cty.geometry.as_ref().is_some_and(|g| geom_contains_point(g, a.lat, a.lon))
                || (a.popularity() >= 0.85 && m <= 10_000.0);
            if ok && best_in.is_none_or(|(pt, pm, _)| t < pt || (t == pt && m < pm)) {
                best_in = Some((t, m, a));
            }
        }
        if let Some((_, _, a)) = best_in {
            return (Some(a), false);
        }
    }

    (best_loc.map(|(_, _, a)| a), false)
}

fn pick_neighbourhood<'a>(
    locals: &'a [TxgAdmin],
    lat: f64,
    lon: f64,
    has_locality: bool,
) -> Option<&'a TxgAdmin> {
    let mut best: Option<(bool, f64, &'a TxgAdmin)> = None;
    for a in locals
        .iter()
        .filter(|a| matches!(a.layer, LAYER_NEIGHBOURHOOD | LAYER_MACROHOOD))
    {
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        if !contains {
            if let Some(ref g) = a.geometry {
                if point_to_poly_edge_m(lat, lon, g) > POLYGON_BORDER_TOLERANCE_M {
                    continue;
                }
            } else if d > 400.0 && has_locality {
                continue;
            }
        }
        if best.is_none_or(|(pc, pd, _)| (contains && !pc) || (contains == pc && d < pd)) {
            best = Some((contains, d, a));
        }
    }
    best.map(|(_, _, nb)| nb)
}

pub(super) fn resolve_txg_admin_hierarchy_inner(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
    addr_postcode: Option<&str>,
) -> (TxgComponents, bool) {
    let mut comps = TxgComponents::default();
    let county_pip = pick_macro_admin(macros, LAYER_COUNTY, lat, lon);
    let region_pip = pick_macro_admin(macros, LAYER_REGION, lat, lon);
    let country_pip = pick_macro_admin(macros, LAYER_COUNTRY, lat, lon);

    comps.county = county_pip.map(|(_, c)| c.name.clone());
    comps.region = region_pip.map(|(_, r)| r.name.clone());
    comps.country = country_pip.map(|(_, co)| co.name.clone());

    let (best_pc, hinted_pc) = pick_postalcode(locals, lat, lon, addr_postcode);
    comps.postcode = best_pc.map(|pc| pc.name.clone());

    let (loc, locality_is_pip) = pick_locality(
        macros,
        locals,
        lat,
        lon,
        county_pip,
        region_pip,
        hinted_pc.or(best_pc),
    );
    comps.locality = loc.map(|a| a.name.clone());
    comps.neighbourhood =
        pick_neighbourhood(locals, lat, lon, comps.locality.is_some()).map(|nb| nb.name.clone());

    (comps, locality_is_pip)
}

pub(super) fn enrich_components_from_matched_ex(
    comps: &mut TxgComponents,
    matched: &[&TxgEntity],
    locality_is_pip: bool,
    lat: f64,
    lon: f64,
) {
    for e in matched {
        match e.layer {
            LAYER_LOCALITY => {
                if comps.locality.is_none()
                    || (!locality_is_pip && haversine_meters(lat, lon, e.lat, e.lon) <= 10_000.0)
                {
                    comps.locality = Some(e.name.clone());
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
    let base_l = base.to_lowercase();
    for val in [
        c.locality.as_ref(),
        c.postcode.as_ref(),
        c.region.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !val.is_empty()
            && !base_l.contains(&val.to_lowercase())
            && !parts.iter().any(|p| p.eq_ignore_ascii_case(val))
        {
            parts.push(val.clone());
        }
    }
    parts.join(", ")
}

pub(super) fn format_postal_lines(c: &TxgComponents, fallback_name: &str) -> Vec<String> {
    let mut line1 = match (&c.housenumber, &c.street) {
        (Some(hn), Some(st)) => format!("{hn} {st}"),
        (None, Some(st)) => st.clone(),
        _ => fallback_name.to_string(),
    };
    if let Some(ref u) = c.unit {
        if !u.is_empty() {
            line1 = format!("{line1} {u}");
        }
    }
    let mut lines = vec![line1];
    let mut line2 = String::new();
    if let Some(ref loc) = c.locality {
        line2.push_str(loc);
    }
    if let Some(ref reg) = c.region {
        if !line2.is_empty() {
            line2.push_str(", ");
        }
        line2.push_str(reg);
    }
    if let Some(ref pc) = c.postcode {
        if !line2.is_empty() {
            line2.push(' ');
        }
        line2.push_str(pc);
    }
    if !line2.is_empty() {
        lines.push(line2);
    }
    lines
}


pub(super) fn entity_dist_m(lat: f64, lon: f64, e: &TxgEntity) -> f64 {
    if e.polyline.len() >= 2 {
        let ls = LineString::from(
            e.polyline
                .iter()
                .map(|&(la, lo)| Coord { x: lo, y: la })
                .collect::<Vec<_>>(),
        );
        point_to_linestring_m(lat, lon, &ls)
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

pub(super) fn point_to_poly_edge_m(lat: f64, lon: f64, geom: &Geometry<f64>) -> f64 {
    if let Some(r) = geom.bounding_rect() {
        let cos_lat = lat.to_radians().cos().abs().max(0.2);
        let pad_lat = 0.015;
        let pad_lon = pad_lat / cos_lat;
        if lat < r.min().y - pad_lat
            || lat > r.max().y + pad_lat
            || lon < r.min().x - pad_lon
            || lon > r.max().x + pad_lon
        {
            return f64::INFINITY;
        }
    }
    match geom {
        Geometry::Polygon(p) => point_to_linestring_m(lat, lon, p.exterior()),
        Geometry::MultiPolygon(mp) => mp
            .0
            .iter()
            .map(|p| point_to_linestring_m(lat, lon, p.exterior()))
            .fold(f64::INFINITY, f64::min),
        _ => f64::INFINITY,
    }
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
