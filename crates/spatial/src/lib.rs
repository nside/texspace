pub mod cover;
pub mod direct;
pub mod s2_footprint;
pub mod wkb;
pub mod wkt;

pub use cover::{cover_geo_geometry, cover_linestring, cover_point, cover_polygon, cover_rect, PointKind};
pub use direct::{parse_direct_location, DirectLocation};
pub use s2_footprint::S2Footprint;
pub use wkt::parse_wkt_polygon;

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
