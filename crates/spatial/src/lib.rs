pub mod cover;
pub mod direct;
pub mod s2_footprint;
pub mod wkb;
pub mod wkt;

pub use cover::{cover_geo_geometry, cover_linestring, cover_point, cover_polygon, cover_rect, PointKind};
pub use direct::{encode_spatial, parse_direct_location, DirectLocation, SpatialEncoding};
pub use s2_footprint::S2Footprint;
pub use wkt::parse_wkt_polygon;

/// Convert a `geo::Geometry` (`Polygon` or `MultiPolygon`) into a compact, MapLibre-ready
/// GeoJSON geometry object (coordinates rounded to 5 decimals ≈ 1.1 m), skipping degenerate rings
/// and antimeridian-crossing rings (`dlon >= 170°`) so global polygons render cleanly without
/// horizontal wrap artifacts.
pub fn geometry_to_compact_geojson(
    geom: &geo::Geometry<f64>,
    max_polys: usize,
) -> Option<serde_json::Value> {
    use geo::BoundingRect;

    fn encode_ring(ring: &geo::LineString<f64>) -> Option<Vec<[f64; 2]>> {
        if ring.0.len() < 4 {
            return None;
        }
        let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut pts: Vec<[f64; 2]> = Vec::with_capacity(ring.0.len());
        for c in &ring.0 {
            if !c.x.is_finite() || !c.y.is_finite() {
                return None;
            }
            min_lon = min_lon.min(c.x);
            max_lon = max_lon.max(c.x);
            let lon = (c.x * 1e5).round() / 1e5;
            let lat = (c.y * 1e5).round() / 1e5;
            if pts.last().is_none_or(|p| p[0] != lon || p[1] != lat) {
                pts.push([lon, lat]);
            }
        }
        if (max_lon - min_lon) >= 170.0 || pts.len() < 3 {
            return None;
        }
        if pts.first() != pts.last() {
            pts.push(pts[0]);
        }
        (pts.len() >= 4).then_some(pts)
    }

    fn encode_polygon(poly: &geo::Polygon<f64>) -> Option<Vec<Vec<[f64; 2]>>> {
        let ext = encode_ring(poly.exterior())?;
        let mut rings = Vec::with_capacity(1 + poly.interiors().len());
        rings.push(ext);
        for hole in poly.interiors() {
            if let Some(h) = encode_ring(hole) {
                rings.push(h);
            }
        }
        Some(rings)
    }

    match geom {
        geo::Geometry::Polygon(p) => {
            let rings = encode_polygon(p)?;
            Some(serde_json::json!({ "type": "Polygon", "coordinates": rings }))
        }
        geo::Geometry::MultiPolygon(mp) => {
            let mut scored: Vec<(f64, &geo::Polygon<f64>)> = mp
                .0
                .iter()
                .filter_map(|p| {
                    let r = p.bounding_rect()?;
                    let area = (r.max().x - r.min().x).abs() * (r.max().y - r.min().y).abs();
                    Some((area, p))
                })
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut polys: Vec<Vec<Vec<[f64; 2]>>> = Vec::new();
            for (_, p) in scored {
                if let Some(rings) = encode_polygon(p) {
                    polys.push(rings);
                    if polys.len() >= max_polys.max(1) {
                        break;
                    }
                }
            }
            if polys.is_empty() {
                None
            } else if polys.len() == 1 {
                Some(serde_json::json!({ "type": "Polygon", "coordinates": polys.remove(0) }))
            } else {
                Some(serde_json::json!({ "type": "MultiPolygon", "coordinates": polys }))
            }
        }
        _ => None,
    }
}

/// Mean Earth radius in meters (WGS84 / IUGG).
pub const EARTH_RADIUS_M: f64 = 6_371_008.8;

/// Backend-agnostic spatial footprint interface used by TEXSPACE search.
/// Designed so S2 (default) and optional H3 (`h3o`) backends can be swapped or benchmarked.
pub trait Footprint: Sized + Clone {
    fn empty() -> Self;
    fn is_empty(&self) -> bool;
    fn cell_count(&self) -> usize;
    fn intersect(&self, other: &Self) -> Self;
    fn overlaps(&self, other: &Self) -> bool;
    fn area_steradians(&self) -> f64;
    fn to_bytes(&self) -> Vec<u8>;
    fn from_bytes(bytes: &[u8]) -> Result<Self, SpatialError>;
}

#[derive(Debug, thiserror::Error)]
pub enum SpatialError {
    #[error("invalid footprint byte length: {0} (must be multiple of 8)")]
    InvalidByteLength(usize),
    #[error("invalid WKB geometry: {0}")]
    InvalidWkb(String),
}

/// Convert unsigned S2 CellId `u64` to SQLite signed `i64` while preserving exact
/// unsigned Hilbert curve sort order across all 6 faces (faces 4 & 5 have MSB=1).
#[inline]
pub const fn cell_to_sqlite_i64(cell_id: u64) -> i64 {
    (cell_id ^ (1u64 << 63)) as i64
}

/// Inverse of [`cell_to_sqlite_i64`].
#[inline]
pub const fn sqlite_i64_to_cell(key: i64) -> u64 {
    (key as u64) ^ (1u64 << 63)
}

/// Great-circle distance between two WGS84 lat/lon coordinates in meters.
pub fn haversine_meters(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let lat1_r = lat1.to_radians();
    let lat2_r = lat2.to_radians();
    let a = (dlat * 0.5).sin().powi(2)
        + lat1_r.cos() * lat2_r.cos() * (dlon * 0.5).sin().powi(2);
    let c = 2.0 * a.sqrt().min(1.0).asin();
    EARTH_RADIUS_M * c
}
