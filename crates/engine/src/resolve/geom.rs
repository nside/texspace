//! Street intersection geometry, polyline snapping, and locality containment checks.

use geo::{Contains, Coord, Geometry, LineString, Point};
use texspace_index::EntityRecord;
use texspace_ingest::Layer;
use texspace_spatial::{haversine_meters, Footprint};
use texspace_text::{is_fine_unit_postcode, normalize_attribute};

use crate::search::Amr;

/// Find the closest crossing/approach point between two sets of candidate Street entities.
pub(super) fn find_best_street_intersection<'a>(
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

/// Returns `true` when `all_ents` contains a matched `Country` or `Region` polygon and
/// `(lat, lon)` lies > ~5.5 km outside every matched polygon of that layer (prevents coarse
/// Level-4 S2 overlaps across national/state borders, e.g. a Canary Islands store in Spain
/// matching Morocco `MA` instead of `Springfield, Massachusetts`).
pub(crate) fn is_outside_matched_admin_polygon(
    all_ents: &[&EntityRecord],
    lat: f64,
    lon: f64,
) -> bool {
    let dlat = 0.05;
    let dlon = 0.05 / lat.to_radians().cos().abs().max(0.2);
    let probes = [
        Point::new(lon, lat),
        Point::new(lon + dlon, lat),
        Point::new(lon - dlon, lat),
        Point::new(lon, lat + dlat),
        Point::new(lon, lat - dlat),
    ];
    for target_layer in [Layer::Country, Layer::Region] {
        let mut has_poly = false;
        let mut inside_any = false;
        for ent in all_ents {
            if ent.layer != target_layer {
                continue;
            }
            let Some(geom) = ent.geometry.as_ref() else {
                continue;
            };
            if !matches!(geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_)) {
                continue;
            }
            has_poly = true;
            let inside = match geom {
                Geometry::Polygon(p) => probes.iter().any(|pt| p.contains(pt)),
                Geometry::MultiPolygon(mp) => probes.iter().any(|pt| mp.contains(pt)),
                _ => false,
            };
            if inside {
                inside_any = true;
                break;
            }
        }
        if has_poly && !inside_any {
            return true;
        }
    }
    false
}

/// Snap a bare `Layer::Street` fallback (no resolved house number) to a matched `Layer::PostalCode`:
/// - For fine unit postcodes (UK/CA/NL ~50-100 m): project onto the street polyline when within
///   150 m, otherwise snap to the unit postcode centroid (within 5 km).
/// - For standard 4/5-digit postcodes (US/DE/FR/IT/ES/AU): project the postcode centroid onto the
///   matched street polyline whenever the street passes within 2.5 km of the postcode centroid,
///   avoiding 3-6 km errors on long multi-ZIP urban arterials (`Market St 19103`, `6th Ave 10014`,
///   `Woodward Ave 48201`).
pub(super) fn snap_street_to_micro_postcode(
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

pub(super) fn closest_point_on_linestring(ls: &LineString<f64>, lat: f64, lon: f64) -> Option<(f64, f64, f64)> {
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
