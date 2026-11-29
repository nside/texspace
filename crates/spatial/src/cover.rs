use geo::{CoordsIter, Geometry};
use s2rst::s1::Angle;
use s2rst::s2::polyline::Polyline;
use s2rst::s2::region_coverer::RegionCoverer;
use s2rst::s2::{Cap, LatLng, Level, Loop, Point, Polygon, Rect};

use crate::{S2Footprint, EARTH_RADIUS_M};

/// Semantic category for point-only entities, controlling their conservative S2 cap radius.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointKind {
    Address,
    Poi,
    Microhood,
    Neighbourhood,
    PostalCode,
    Locality,
    County,
    Region,
}

impl PointKind {
    /// Conservative radius in meters so point-only features reliably intersect overlapping
    /// streets, POIs, or administrative boundaries.
    pub const fn default_radius_m(self) -> f64 {
        match self {
            PointKind::Address => 80.0,
            PointKind::Poi => 150.0,
            PointKind::Microhood => 750.0,
            PointKind::Neighbourhood => 1_500.0,
            PointKind::PostalCode => 3_000.0,
            PointKind::Locality => 4_000.0,
            PointKind::County => 15_000.0,
            PointKind::Region => 50_000.0,
        }
    }
}

/// Cover a `(lat, lon)` point with a conservative, hole-free spherical disk of `radius_m` meters.
/// Combines S2 `Cap` covering with an explicit interior lat/lon cell grid at the cap's target S2
/// level so disks straddling S2 face boundaries or the Prime Meridian (e.g. London at `0°` lon)
/// can NEVER leave interior holes.
pub fn cover_point(lat: f64, lon: f64, radius_m: f64, max_cells: usize) -> S2Footprint {
    if !is_valid_lat_lon(lat, lon) {
        return S2Footprint::default();
    }
    let eff_radius = radius_m.max(10.0);
    let center = LatLng::from_degrees(lat, lon).to_point();
    let angle = Angle::from_radians(eff_radius / EARTH_RADIUS_M);
    let cap = Cap::from_center_angle(center, angle);
    let max_level = if eff_radius >= 10_000.0 {
        11
    } else if eff_radius >= 2_000.0 {
        13
    } else if eff_radius >= 500.0 {
        14
    } else {
        16
    };
    let eff_max_cells = if eff_radius >= 5_000.0 {
        max_cells.max(12)
    } else {
        max_cells.max(1)
    };
    let coverer = RegionCoverer::new()
        .min_level(Level::new(4))
        .max_level(Level::new(max_level))
        .max_cells(eff_max_cells);
    let union = coverer.covering(&cap);
    let mut raw: Vec<u64> = S2Footprint::from_cell_union(&union).cells().to_vec();

    // For multi-kilometer point radii (polygon-less localities/megacities like London/Tokyo/Berlin),
    // also sample a dense interior grid at `grid_level` inside the radius disk so every interior
    // point is guaranteed covered even across S2 face/Prime-Meridian boundaries.
    if eff_radius >= 1_500.0 {
        let grid_level = Level::new(if eff_radius >= 15_000.0 {
            10
        } else if eff_radius >= 5_000.0 {
            11
        } else {
            12
        });
        let dlat = eff_radius / 111_320.0;
        let cos_lat = lat.to_radians().cos().abs().max(0.15);
        let dlon = dlat / cos_lat;
        let steps: i32 = 8;
        for iy in -steps..=steps {
            let fy = (iy as f64) / (steps as f64);
            let p_lat = (lat + fy * dlat).clamp(-89.9, 89.9);
            for ix in -steps..=steps {
                let fx = (ix as f64) / (steps as f64);
                if fx * fx + fy * fy > 1.08 {
                    continue;
                }
                let mut p_lon = lon + fx * dlon;
                if p_lon > 180.0 {
                    p_lon -= 360.0;
                } else if p_lon < -180.0 {
                    p_lon += 360.0;
                }
                let cid = s2rst::s2::CellId::from_lat_lng(&LatLng::from_degrees(p_lat, p_lon))
                    .parent_at_level(grid_level)
                    .0;
                raw.push(cid);
            }
        }
    }

    let mut fp = S2Footprint::from_raw_cells(raw);
    fp.coarsen_to_max_cells(eff_max_cells.max(16));
    fp
}

/// Cover a geographic bounding box `(min_lat, min_lon, max_lat, max_lon)`.
pub fn cover_rect(
    min_lat: f64,
    min_lon: f64,
    max_lat: f64,
    max_lon: f64,
    max_cells: usize,
) -> S2Footprint {
    let lo = LatLng::from_degrees(min_lat.clamp(-90.0, 90.0), min_lon.clamp(-180.0, 180.0));
    let hi = LatLng::from_degrees(max_lat.clamp(-90.0, 90.0), max_lon.clamp(-180.0, 180.0));
    let rect = Rect::from_point_pair(lo, hi);
    let coverer = RegionCoverer::new()
        .min_level(Level::new(2))
        .max_level(Level::new(15))
        .max_cells(max_cells.max(1));
    let union = coverer.covering(&rect);
    S2Footprint::from_cell_union(&union)
}

/// Cover a `(lat, lon)` polyline at road-appropriate S2 resolution (level <= 15 ≈ 280 m).
pub fn cover_linestring(lat_lons: &[(f64, f64)], max_cells: usize) -> S2Footprint {
    let pts = dedup_points(lat_lons);
    if pts.is_empty() {
        return S2Footprint::default();
    }
    if pts.len() == 1 {
        let ll = LatLng::from_point(pts[0]);
        return cover_point(ll.lat.degrees(), ll.lng.degrees(), 150.0, max_cells.min(8));
    }
    let poly = Polyline::new(pts);
    let coverer = RegionCoverer::new()
        .min_level(Level::new(4))
        .max_level(Level::new(15))
        .max_cells(max_cells.max(1));
    let union = coverer.covering(&poly);
    S2Footprint::from_cell_union(&union)
}

/// Cover a closed `(lat, lon)` polygon exterior ring.
/// Automatically fixes orientation (CW -> CCW) and falls back to the ring's bounding
/// rectangle if real-world GIS data contains a self-intersecting or degenerate ring.
pub fn cover_polygon(ring_lat_lons: &[(f64, f64)], max_cells: usize) -> S2Footprint {
    let mut pts = dedup_points(ring_lat_lons);
    // Strip explicit closing vertex (GeoJSON repeats first point at end).
    if pts.len() >= 2 && pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() < 3 {
        if let Some(p) = pts.first() {
            let ll = LatLng::from_point(*p);
            return cover_point(ll.lat.degrees(), ll.lng.degrees(), 200.0, max_cells.min(8));
        }
        return S2Footprint::default();
    }

    // Simplify ultra-high-vertex state/coastline rings slightly if huge (> 2500 vertices)
    // to keep build-time S2 covering fast while remaining conservative via bbox/subsampling.
    let pts = if pts.len() > 2500 {
        let step = (pts.len() / 2000).max(2);
        pts.into_iter().step_by(step).collect()
    } else {
        pts
    };

    if let Some(mut s2loop) = try_build_valid_loop(pts) {
        // Ensure the loop encloses the smaller hemisphere (< 2π steradians).
        if s2loop.area() > 2.0 * std::f64::consts::PI {
            s2loop.invert();
        }
        if s2loop.validate().is_ok() {
            let poly = Polygon::from_loops(vec![s2loop]);
            let coverer = RegionCoverer::new()
                .min_level(Level::new(2))
                .max_level(Level::new(15))
                .max_cells(max_cells.max(1));
            let union = coverer.covering(&poly);
            if !union.is_empty() {
                return S2Footprint::from_cell_union(&union);
            }
        }
    }

    // Conservative fallback: cover bounding rect of the ring.
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    for &(lat, lon) in ring_lat_lons {
        if is_valid_lat_lon(lat, lon) {
            min_lat = min_lat.min(lat);
            max_lat = max_lat.max(lat);
            min_lon = min_lon.min(lon);
            max_lon = max_lon.max(lon);
        }
    }
    if min_lat.is_finite() {
        cover_rect(min_lat, min_lon, max_lat, max_lon, max_cells)
    } else {
        S2Footprint::default()
    }
}

/// Cover any `geo::Geometry<f64>` (where `x = lon`, `y = lat`).
pub fn cover_geo_geometry(
    geom: &Geometry<f64>,
    point_radius_m: f64,
    max_cells: usize,
) -> S2Footprint {
    match geom {
        Geometry::Point(p) => cover_point(p.y(), p.x(), point_radius_m, max_cells.min(8)),
        Geometry::MultiPoint(mp) => {
            let fps: Vec<S2Footprint> = mp
                .iter()
                .map(|p| cover_point(p.y(), p.x(), point_radius_m, 4))
                .collect();
            S2Footprint::union_many(fps, Some(max_cells))
        }
        Geometry::Line(line) => {
            cover_linestring(&[(line.start.y, line.start.x), (line.end.y, line.end.x)], max_cells)
        }
        Geometry::LineString(ls) => {
            let coords: Vec<(f64, f64)> = ls.coords_iter().map(|c| (c.y, c.x)).collect();
            cover_linestring(&coords, max_cells)
        }
        Geometry::MultiLineString(mls) => {
            let per_line = (max_cells / mls.0.len().max(1)).clamp(4, max_cells);
            let fps: Vec<S2Footprint> = mls
                .0
                .iter()
                .map(|ls| {
                    let coords: Vec<(f64, f64)> = ls.coords_iter().map(|c| (c.y, c.x)).collect();
                    cover_linestring(&coords, per_line)
                })
                .collect();
            S2Footprint::union_many(fps, Some(max_cells))
        }
        Geometry::Polygon(poly) => {
            let ring: Vec<(f64, f64)> = poly.exterior().coords_iter().map(|c| (c.y, c.x)).collect();
            cover_polygon(&ring, max_cells)
        }
        Geometry::MultiPolygon(mp) => {
            let per_poly = (max_cells / mp.0.len().max(1)).clamp(4, max_cells);
            let fps: Vec<S2Footprint> = mp
                .0
                .iter()
                .map(|poly| {
                    let ring: Vec<(f64, f64)> =
                        poly.exterior().coords_iter().map(|c| (c.y, c.x)).collect();
                    cover_polygon(&ring, per_poly)
                })
                .collect();
            S2Footprint::union_many(fps, Some(max_cells))
        }
        Geometry::GeometryCollection(gc) => {
            let fps: Vec<S2Footprint> = gc
                .0
                .iter()
                .map(|g| cover_geo_geometry(g, point_radius_m, max_cells))
                .collect();
            S2Footprint::union_many(fps, Some(max_cells))
        }
        Geometry::Rect(r) => {
            let min = r.min();
            let max = r.max();
            cover_rect(min.y, min.x, max.y, max.x, max_cells)
        }
        Geometry::Triangle(t) => {
            let (v1, v2, v3) = (t.v1(), t.v2(), t.v3());
            let ring = [(v1.y, v1.x), (v2.y, v2.x), (v3.y, v3.x)];
            cover_polygon(&ring, max_cells)
        }
    }
}

fn try_build_valid_loop(pts: Vec<Point>) -> Option<Loop> {
    if pts.len() < 3 {
        return None;
    }
    // Guard against antipodal adjacent edges that can fail Loop validation.
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        let dot = a.0.x * b.0.x + a.0.y * b.0.y + a.0.z * b.0.z;
        if dot < -0.999999 || dot > 0.999999999999 {
            return None;
        }
    }
    let s2loop = Loop::new(pts);
    if s2loop.validate().is_ok() {
        Some(s2loop)
    } else {
        None
    }
}

fn dedup_points(lat_lons: &[(f64, f64)]) -> Vec<Point> {
    let mut pts: Vec<Point> = Vec::with_capacity(lat_lons.len());
    for &(lat, lon) in lat_lons {
        if !is_valid_lat_lon(lat, lon) {
            continue;
        }
        let p = LatLng::from_degrees(lat, lon).to_point();
        if let Some(&prev) = pts.last() {
            if prev == p {
                continue;
            }
            let dot = prev.0.x * p.0.x + prev.0.y * p.0.y + prev.0.z * p.0.z;
            if dot > 0.999999999999 {
                continue;
            }
        }
        pts.push(p);
    }
    pts
}

#[inline]
pub fn is_valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
        && !(lat == 0.0 && lon == 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Footprint;

    #[test]
    fn megacity_point_cover_is_hole_free_across_prime_meridian() {
        let london = cover_point(51.507446, -0.127765, 25_000.0, 4);
        // Marylebone Baker St, Downing St, Tower Bridge, Canary Wharf, Paddington — all inside 25 km
        for (la, lo) in [
            (51.5215, -0.1573),
            (51.5034, -0.1276),
            (51.5055, -0.0754),
            (51.5054, -0.0235),
            (51.5154, -0.1755),
            (51.5007, 0.0032),
        ] {
            let pt = cover_point(la, lo, 100.0, 4);
            assert!(
                !london.intersect(&pt).is_empty(),
                "London 25km footprint missed interior point ({la}, {lo})"
            );
        }
    }
}
