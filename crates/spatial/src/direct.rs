//! Direct spatial & GIS input parsers (0 index/network I/O):
//! - S2 Cell IDs & tokens (`s2:80858014`, `0x8085801400000000`, 16-hex, 18–19 digit `u64`, mixed-hex tokens)
//! - H3 hexagonal cell indices (`8928308280fffff`, `h3:8928308280fffff`)
//! - Slippy map tiles (`14/2620/6331`, `tile:14/2620/6331`) & Bing quadkeys (`qk:0230102033`)
//! - Geohashes (`gh:9q8yyk8`, `geohash:9q8yyk8`)
//! - Open Location Codes / Plus Codes (`849VCWC8+R9`) with exact cell bbox & polygon
//! - DMS / DDM coordinates (`37°46'29.6"N 122°25'09.8"W`, `45°27.66'N 73°45.01'W`)
//! - Decimal WGS84 coordinates (`37.7749, -122.4194`, `35.6812°N, 139.7671°E`)
//! - WKT (`POINT(-122.4194 37.7749)`, `SRID=4326;POINT(...)`, `POLYGON((...))`)
//! - RFC 5870 `geo:` URIs (`geo:37.7749,-122.4194?z=15`)
//! - Map URLs (Google Maps `@lat,lon,15z` / `?q=lat,lon` / `!3d...!4d...`, Apple Maps `ll=`, OSM `#map=z/lat/lon`, Bing `cp=lat~lon`)

use std::str::FromStr;

use geo::BoundingRect;
use h3o::{CellIndex as H3CellIndex, LatLng as H3LatLng, Resolution as H3Resolution};
use s2rst::s2::{Cell, CellId, CellVertex, LatLng as S2LatLng, Level as S2Level};
use serde::{Deserialize, Serialize};
use texspace_text::{
    decode_full_plus_code_bounds, is_fine_unit_postcode, parse_direct_coordinate,
};

use crate::wkt::parse_wkt_polygon;

/// Parsed direct spatial location with optional cell/region bounding box and closed GeoJSON ring.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirectLocation {
    pub lat: f64,
    pub lon: f64,
    /// `"s2"`, `"h3"`, `"tile"`, `"quadkey"`, `"geohash"`, `"plus_code"`,
    /// `"dms"`, `"coordinate"`, `"wkt"`, `"geo_uri"`, or `"map_url"`.
    pub kind: &'static str,
    /// Human-readable canonical label.
    pub label: String,
    /// Optional bounding box `[min_lat, min_lon, max_lat, max_lon]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    /// Optional closed GeoJSON polygon ring `[[lon, lat], ...]` for cell/tile overlay rendering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polygon: Option<Vec<[f64; 2]>>,
    /// Suggested MapLibre zoom level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
}

/// Attempt to parse `raw` as any supported direct spatial/GIS input.
/// Designed with strict collision guards so real addresses, postal codes (US/CA/UK/NL/BR/JP),
/// APNs, and IATA airport codes never false-trigger.
pub fn parse_direct_location(raw: &str) -> Option<DirectLocation> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 1024 {
        return None;
    }

    // 1. Map URLs (Google Maps, Apple Maps, OpenStreetMap, Bing Maps).
    if let Some(loc) = parse_map_url(trimmed) {
        return Some(loc);
    }

    // Non-URL direct inputs are always compact.
    if trimmed.len() > 160 && !trimmed.to_ascii_uppercase().contains("POLYGON") {
        return None;
    }

    // 2. RFC 5870 `geo:` URI.
    if let Some(loc) = parse_geo_uri(trimmed) {
        return Some(loc);
    }

    // 3. WKT `POINT(...)` / `POLYGON((...))` (with optional `SRID=4326;`).
    if let Some(loc) = parse_wkt_location(trimmed) {
        return Some(loc);
    }

    // 4. Explicit prefixed spatial indices (`s2:`, `h3:`, `tile:`, `xyz:`, `qk:`, `quadkey:`, `gh:`, `geohash:`).
    if let Some(loc) = parse_prefixed_index(trimmed) {
        return Some(loc);
    }

    // 5. Full Open Location Code / Plus Code (`849VCWC8+R9`) with exact bbox & polygon.
    if let Some((lat, lon, min_lat, min_lon, max_lat, max_lon)) =
        decode_full_plus_code_bounds(trimmed)
    {
        let code = trimmed.to_ascii_uppercase();
        let (bbox, polygon) = rect_bbox_polygon(min_lat, min_lon, max_lat, max_lon);
        let span = (max_lat - min_lat).abs().max((max_lon - min_lon).abs());
        let zoom = Some(zoom_for_deg_span(span));
        return Some(DirectLocation {
            lat,
            lon,
            kind: "plus_code",
            label: format!("Plus Code {code}"),
            bbox,
            polygon,
            zoom,
        });
    }

    // 6. Bare H3 hex cell index (exact 15 hex chars starting with `'8'`, checked before bare S2).
    if let Some(loc) = parse_bare_h3(trimmed) {
        return Some(loc);
    }

    // 7. Bare S2 cell ID (`0x<16 hex>`, 16-char hex, 18–19 digit u64, or mixed-hex 7–15 char token).
    if let Some(loc) = parse_bare_s2(trimmed) {
        return Some(loc);
    }

    // 8. Bare Slippy map tile (`z/x/y`, e.g. `14/2620/6331`).
    if let Some(loc) = parse_tile_xyz(trimmed, false) {
        return Some(loc);
    }

    // 9. DMS / DDM coordinates (`37°46'29.6"N 122°25'09.8"W`, `45°27.66'N 73°45.01'W`).
    if let Some(loc) = parse_dms_ddm(trimmed) {
        return Some(loc);
    }

    // 10. Decimal WGS84 coordinates (`37.7749, -122.4194`, `35.6812°N 139.7671°E`).
    if let Some((lat, lon, kind)) = parse_direct_coordinate(trimmed) {
        return Some(DirectLocation {
            lat,
            lon,
            kind,
            label: format!("{lat:.6}, {lon:.6}"),
            bbox: None,
            polygon: None,
            zoom: Some(16.0),
        });
    }

    None
}

fn valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

fn rect_bbox_polygon(
    min_lat: f64,
    min_lon: f64,
    max_lat: f64,
    max_lon: f64,
) -> (Option<[f64; 4]>, Option<Vec<[f64; 2]>>) {
    if !valid_lat_lon(min_lat, min_lon)
        || !valid_lat_lon(max_lat, max_lon)
        || (max_lon - min_lon).abs() >= 180.0
    {
        return (None, None);
    }
    let bbox = [min_lat, min_lon, max_lat, max_lon];
    let poly = vec![
        [min_lon, min_lat],
        [max_lon, min_lat],
        [max_lon, max_lat],
        [min_lon, max_lat],
        [min_lon, min_lat],
    ];
    (Some(bbox), Some(poly))
}

fn ring_bbox_polygon(mut ring: Vec<[f64; 2]>) -> (Option<[f64; 4]>, Option<Vec<[f64; 2]>>) {
    if ring.len() < 3 {
        return (None, None);
    }
    let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
    for &[lon, lat] in &ring {
        if !valid_lat_lon(lat, lon) {
            return (None, None);
        }
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
    }
    if (max_lon - min_lon) >= 180.0 {
        return (None, None);
    }
    if ring.first() != ring.last() {
        ring.push(ring[0]);
    }
    (Some([min_lat, min_lon, max_lat, max_lon]), Some(ring))
}

fn zoom_for_deg_span(span_deg: f64) -> f64 {
    if !span_deg.is_finite() || span_deg <= 0.0 {
        return 16.0;
    }
    (360.0 / (span_deg * 2.2)).log2().clamp(1.5, 18.0)
}

// ---------------------------------------------------------------------------
// 1. S2 Cell IDs & Tokens
// ---------------------------------------------------------------------------

fn s2_cell_to_direct(cid: CellId) -> Option<DirectLocation> {
    if !cid.is_valid() {
        return None;
    }
    let center = cid.to_lat_lng();
    let lat = center.lat.degrees();
    let lon = center.lng.degrees();
    if !valid_lat_lon(lat, lon) {
        return None;
    }
    let lvl = cid.level().as_u8();
    let cell = Cell::from_cell_id(cid);
    let mut ring: Vec<[f64; 2]> = Vec::with_capacity(5);
    for v in CellVertex::ALL {
        let ll = S2LatLng::from_point(cell.vertex(v));
        ring.push([ll.lng.degrees(), ll.lat.degrees()]);
    }
    let (bbox, polygon) = ring_bbox_polygon(ring);
    let tok = cid.to_token();
    let zoom = Some(((lvl as f64) * 0.88 + 1.5).clamp(1.5, 18.0));
    Some(DirectLocation {
        lat,
        lon,
        kind: "s2",
        label: format!("S2 L{lvl} · {tok}"),
        bbox,
        polygon,
        zoom,
    })
}

fn parse_s2_value(val: &str, explicit_prefix: bool) -> Option<DirectLocation> {
    let s = val.trim();
    if s.is_empty() || s.len() > 24 || s.contains(char::is_whitespace) {
        return None;
    }

    // 0x<hex> 64-bit S2 CellId
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if (!explicit_prefix && hex.len() != 16)
            || hex.is_empty()
            || hex.len() > 16
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let raw = u64::from_str_radix(hex, 16).ok()?;
        let cid = CellId(raw);
        return s2_cell_to_direct(cid);
    }

    // Decimal u64 S2 CellId (`9260951548238430208`)
    if s.bytes().all(|b| b.is_ascii_digit()) {
        if (18..=20).contains(&s.len()) {
            if let Ok(raw) = s.parse::<u64>() {
                let cid = CellId(raw);
                if cid.is_valid() && (explicit_prefix || cid.level().as_u8() >= 1) {
                    return s2_cell_to_direct(cid);
                }
            }
        }
        if explicit_prefix && s.len() <= 16 {
            let cid = CellId::from_token(&s.to_ascii_lowercase());
            if cid.is_valid() {
                return s2_cell_to_direct(cid);
            }
            if let Ok(raw) = s.parse::<u64>() {
                let cid = CellId(raw);
                if cid.is_valid() {
                    return s2_cell_to_direct(cid);
                }
            }
        }
        // Bare 16-digit hex S2 ID (`8085801400000000`)
        if !explicit_prefix && s.len() == 16 {
            if let Ok(raw) = u64::from_str_radix(s, 16) {
                let cid = CellId(raw);
                if cid.is_valid() && cid.level().as_u8() >= 1 {
                    return s2_cell_to_direct(cid);
                }
            }
        }
        return None;
    }

    // Hex S2 token (`80858014`, `8085801400000000`, `89c259c`, `4cc38b1`)
    if s.len() <= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        let lower = s.to_ascii_lowercase();
        if !explicit_prefix {
            if s.len() < 7 {
                return None;
            }
            if s.len() != 16 {
                let has_digit = lower.bytes().any(|b| b.is_ascii_digit());
                let has_alpha = lower.bytes().any(|b| b.is_ascii_alphabetic());
                if !(has_digit && has_alpha) || is_fine_unit_postcode(&lower) {
                    return None;
                }
            }
        }
        let cid = CellId::from_token(&lower);
        if cid.is_valid() && (explicit_prefix || cid.level().as_u8() >= 1) {
            return s2_cell_to_direct(cid);
        }
    }

    None
}

fn parse_bare_s2(raw: &str) -> Option<DirectLocation> {
    parse_s2_value(raw, false)
}

// ---------------------------------------------------------------------------
// 2. H3 Hexagonal Cell Index
// ---------------------------------------------------------------------------

fn h3_cell_to_direct(cell: H3CellIndex) -> Option<DirectLocation> {
    let center = h3o::LatLng::from(cell);
    let lat = center.lat();
    let lon = center.lng();
    if !valid_lat_lon(lat, lon) {
        return None;
    }
    let boundary = cell.boundary();
    let ring: Vec<[f64; 2]> = boundary.iter().map(|p| [p.lng(), p.lat()]).collect();
    let (bbox, polygon) = ring_bbox_polygon(ring);
    let res = u8::from(cell.resolution());
    let zoom = Some(match res {
        0 => 2.0,
        1 => 3.5,
        2 => 5.0,
        3 => 6.0,
        4 => 7.5,
        5 => 9.0,
        6 => 10.5,
        7 => 12.0,
        8 => 13.5,
        9 => 15.0,
        10 => 16.0,
        11 => 17.0,
        _ => 18.0,
    });
    Some(DirectLocation {
        lat,
        lon,
        kind: "h3",
        label: format!("H3 R{res} · {cell}"),
        bbox,
        polygon,
        zoom,
    })
}

fn parse_h3_value(val: &str, explicit_prefix: bool) -> Option<DirectLocation> {
    let s = val
        .trim()
        .strip_prefix("0x")
        .or_else(|| val.trim().strip_prefix("0X"))
        .unwrap_or(val.trim());
    if s.len() != 15 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if !explicit_prefix && !s.starts_with('8') {
        return None;
    }
    let cell = H3CellIndex::from_str(&s.to_ascii_lowercase()).ok()?;
    h3_cell_to_direct(cell)
}

fn parse_bare_h3(raw: &str) -> Option<DirectLocation> {
    parse_h3_value(raw, false)
}

// ---------------------------------------------------------------------------
// 3. Slippy Map Tiles (`z/x/y`) & Bing Quadkeys (`qk:...`)
// ---------------------------------------------------------------------------

fn tile_to_direct(z: u32, x: u32, y: u32, kind: &'static str, label: String) -> Option<DirectLocation> {
    if z > 22 {
        return None;
    }
    let max_coord = 1u32.checked_shl(z)?;
    if x >= max_coord || y >= max_coord {
        return None;
    }
    let n = max_coord as f64;
    let lon_min = (x as f64) / n * 360.0 - 180.0;
    let lon_max = ((x + 1) as f64) / n * 360.0 - 180.0;
    let lat_max = (std::f64::consts::PI * (1.0 - 2.0 * (y as f64) / n))
        .sinh()
        .atan()
        .to_degrees();
    let lat_min = (std::f64::consts::PI * (1.0 - 2.0 * ((y + 1) as f64) / n))
        .sinh()
        .atan()
        .to_degrees();
    let lat = (lat_min + lat_max) * 0.5;
    let lon = (lon_min + lon_max) * 0.5;
    let (bbox, polygon) = rect_bbox_polygon(lat_min, lon_min, lat_max, lon_max);
    Some(DirectLocation {
        lat,
        lon,
        kind,
        label,
        bbox,
        polygon,
        zoom: Some((z as f64).clamp(1.5, 18.0)),
    })
}

fn parse_tile_xyz(raw: &str, explicit_prefix: bool) -> Option<DirectLocation> {
    let s = raw.trim();
    if s.contains(char::is_whitespace) {
        return None;
    }
    let mut parts = s.split('/');
    let zs = parts.next()?;
    let xs = parts.next()?;
    let ys = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if zs.is_empty() || xs.is_empty() || ys.is_empty() {
        return None;
    }
    if !zs.bytes().all(|b| b.is_ascii_digit())
        || !xs.bytes().all(|b| b.is_ascii_digit())
        || !ys.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // Reject zero-padded date-like strings such as `04/12/2026` when bare.
    if !explicit_prefix
        && ((zs.len() > 1 && zs.starts_with('0'))
            || (xs.len() > 1 && xs.starts_with('0'))
            || (ys.len() > 1 && ys.starts_with('0')))
    {
        return None;
    }
    let z: u32 = zs.parse().ok()?;
    let x: u32 = xs.parse().ok()?;
    let y: u32 = ys.parse().ok()?;
    if !explicit_prefix && z == 0 {
        return None;
    }
    tile_to_direct(z, x, y, "tile", format!("Tile {z}/{x}/{y}"))
}

fn parse_quadkey(val: &str) -> Option<DirectLocation> {
    let s = val.trim();
    if s.is_empty() || s.len() > 22 || !s.bytes().all(|b| matches!(b, b'0'..=b'3')) {
        return None;
    }
    let z = s.len() as u32;
    let mut x = 0u32;
    let mut y = 0u32;
    for (i, b) in s.bytes().enumerate() {
        let mask = 1u32 << (z - 1 - i as u32);
        match b {
            b'0' => {}
            b'1' => x |= mask,
            b'2' => y |= mask,
            b'3' => {
                x |= mask;
                y |= mask;
            }
            _ => return None,
        }
    }
    tile_to_direct(z, x, y, "quadkey", format!("Quadkey {s} ({z}/{x}/{y})"))
}

// ---------------------------------------------------------------------------
// 4. Geohash (`gh:...` / `geohash:...`)
// ---------------------------------------------------------------------------

const GEOHASH_BASE32: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

fn parse_geohash(val: &str) -> Option<DirectLocation> {
    let s = val.trim().to_ascii_lowercase();
    if s.is_empty() || s.len() > 12 {
        return None;
    }
    let mut lat_lo = -90.0f64;
    let mut lat_hi = 90.0f64;
    let mut lon_lo = -180.0f64;
    let mut lon_hi = 180.0f64;
    let mut is_lon = true;

    for b in s.bytes() {
        let v = GEOHASH_BASE32.iter().position(|&c| c == b)?;
        for bit in (0..5).rev() {
            let set = (v & (1 << bit)) != 0;
            if is_lon {
                let mid = (lon_lo + lon_hi) * 0.5;
                if set {
                    lon_lo = mid;
                } else {
                    lon_hi = mid;
                }
            } else {
                let mid = (lat_lo + lat_hi) * 0.5;
                if set {
                    lat_lo = mid;
                } else {
                    lat_hi = mid;
                }
            }
            is_lon = !is_lon;
        }
    }

    let lat = (lat_lo + lat_hi) * 0.5;
    let lon = (lon_lo + lon_hi) * 0.5;
    let (bbox, polygon) = rect_bbox_polygon(lat_lo, lon_lo, lat_hi, lon_hi);
    let zoom = Some(match s.len() {
        1 => 2.0,
        2 => 4.0,
        3 => 6.0,
        4 => 8.5,
        5 => 11.0,
        6 => 13.5,
        7 => 15.5,
        8 => 17.0,
        _ => 18.0,
    });
    Some(DirectLocation {
        lat,
        lon,
        kind: "geohash",
        label: format!("Geohash {s}"),
        bbox,
        polygon,
        zoom,
    })
}

fn parse_prefixed_index(raw: &str) -> Option<DirectLocation> {
    let (pfx, rest) = raw.split_once(':')?;
    let pfx_l = pfx.trim().to_ascii_lowercase();
    let rest = rest.trim();
    match pfx_l.as_str() {
        "s2" | "s2cell" => parse_s2_value(rest, true),
        "h3" | "h3cell" => parse_h3_value(rest, true),
        "tile" | "xyz" => parse_tile_xyz(rest, true),
        "qk" | "quadkey" => parse_quadkey(rest),
        "gh" | "geohash" => parse_geohash(rest),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 5. RFC 5870 `geo:` URI & WKT `POINT(...)` / `POLYGON((...))`
// ---------------------------------------------------------------------------

fn parse_geo_uri(raw: &str) -> Option<DirectLocation> {
    let rest = if raw.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("geo:")) {
        &raw[4..]
    } else {
        return None;
    };
    let mut zoom: Option<f64> = None;
    let coord_part = rest.split([';', '?']).next()?.trim();
    for seg in rest.split([';', '?', '&']).skip(1) {
        if let Some((k, v)) = seg.split_once('=') {
            if k.eq_ignore_ascii_case("z") {
                if let Ok(zv) = v.trim().parse::<f64>() {
                    if zv.is_finite() {
                        zoom = Some(zv.clamp(1.0, 20.0));
                    }
                }
            }
        }
    }
    let parts: Vec<&str> = coord_part.split(',').map(str::trim).collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let lat: f64 = parts[0].parse().ok()?;
    let lon: f64 = parts[1].parse().ok()?;
    if !valid_lat_lon(lat, lon) {
        return None;
    }
    Some(DirectLocation {
        lat,
        lon,
        kind: "geo_uri",
        label: format!("{lat:.6}, {lon:.6}"),
        bbox: None,
        polygon: None,
        zoom: zoom.or(Some(16.0)),
    })
}

fn parse_wkt_location(raw: &str) -> Option<DirectLocation> {
    let mut s = raw.trim();
    // Optional PostGIS EWKT `SRID=4326;` prefix.
    if s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("srid=")) {
        if let Some((_, after)) = s.split_once(';') {
            s = after.trim();
        }
    }
    let upper = s.to_ascii_uppercase();
    if upper.starts_with("POINT") {
        let open = s.find('(')?;
        let close = s.rfind(')')?;
        if close <= open {
            return None;
        }
        let header = upper[5..open].trim();
        if !matches!(header, "" | "Z" | "M" | "ZM") {
            return None;
        }
        let nums: Vec<&str> = s[open + 1..close].split_whitespace().collect();
        if !(2..=4).contains(&nums.len()) {
            return None;
        }
        // WKT is strictly X Y = lon lat.
        let lon: f64 = nums[0].parse().ok()?;
        let lat: f64 = nums[1].parse().ok()?;
        if !valid_lat_lon(lat, lon) {
            return None;
        }
        return Some(DirectLocation {
            lat,
            lon,
            kind: "wkt",
            label: format!("WKT POINT({lon:.6} {lat:.6})"),
            bbox: None,
            polygon: None,
            zoom: Some(16.0),
        });
    }
    if upper.starts_with("POLYGON") {
        let geom = parse_wkt_polygon(s)?;
        let rect = geom.bounding_rect()?;
        let min_lon = rect.min().x;
        let min_lat = rect.min().y;
        let max_lon = rect.max().x;
        let max_lat = rect.max().y;
        let lat = (min_lat + max_lat) * 0.5;
        let lon = (min_lon + max_lon) * 0.5;
        if !valid_lat_lon(lat, lon) {
            return None;
        }
        let ring: Vec<[f64; 2]> = match geom {
            geo::Geometry::Polygon(p) => p.exterior().0.iter().map(|c| [c.x, c.y]).collect(),
            _ => Vec::new(),
        };
        let (bbox, polygon) = if ring.len() >= 4 {
            ring_bbox_polygon(ring)
        } else {
            rect_bbox_polygon(min_lat, min_lon, max_lat, max_lon)
        };
        let span = (max_lat - min_lat).abs().max((max_lon - min_lon).abs());
        return Some(DirectLocation {
            lat,
            lon,
            kind: "wkt",
            label: format!("WKT POLYGON ({lat:.5}, {lon:.5})"),
            bbox,
            polygon,
            zoom: Some(zoom_for_deg_span(span)),
        });
    }
    None
}

// ---------------------------------------------------------------------------
// 6. Map URLs (Google Maps, Apple Maps, OpenStreetMap, Bing Maps)
// ---------------------------------------------------------------------------

fn parse_map_url(raw: &str) -> Option<DirectLocation> {
    let lower = raw.to_ascii_lowercase();
    let looks_like_map_url = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.contains("google.com/maps")
        || lower.contains("maps.google.")
        || lower.contains("maps.apple.com")
        || lower.contains("openstreetmap.org")
        || lower.contains("osm.org")
        || lower.contains("bing.com/maps");
    if !looks_like_map_url {
        return None;
    }

    // OpenStreetMap `#map=16/37.7749/-122.4194`
    if let Some(pos) = lower.find("map=") {
        let tail = &raw[pos + 4..];
        let seg = tail.split(['&', '#', ' ']).next().unwrap_or(tail);
        let parts: Vec<&str> = seg.split('/').collect();
        if parts.len() == 3 {
            if let (Ok(z), Ok(lat), Ok(lon)) = (
                parts[0].parse::<f64>(),
                parts[1].parse::<f64>(),
                parts[2].parse::<f64>(),
            ) {
                if valid_lat_lon(lat, lon) && z.is_finite() {
                    return Some(DirectLocation {
                        lat,
                        lon,
                        kind: "map_url",
                        label: format!("{lat:.6}, {lon:.6}"),
                        bbox: None,
                        polygon: None,
                        zoom: Some(z.clamp(1.0, 20.0)),
                    });
                }
            }
        }
    }

    // Extract optional zoom from `@lat,lon,15z`, `z=15`, `zoom=15`, `lvl=15`.
    let mut url_zoom: Option<f64> = None;
    let mut at_coords: Option<(f64, f64)> = None;
    if let Some(at_pos) = raw.find('@') {
        let tail = &raw[at_pos + 1..];
        let seg = tail.split(['/', '?', '#', '&']).next().unwrap_or(tail);
        let parts: Vec<&str> = seg.split(',').collect();
        if parts.len() >= 2 {
            if let (Ok(lat), Ok(lon)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>()) {
                if valid_lat_lon(lat, lon) {
                    at_coords = Some((lat, lon));
                    if let Some(zp) = parts.get(2) {
                        if let Some(znum) = zp.strip_suffix('z').or_else(|| zp.strip_suffix('Z')) {
                            if let Ok(z) = znum.parse::<f64>() {
                                if z.is_finite() {
                                    url_zoom = Some(z.clamp(1.0, 20.0));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Google Maps exact pin `!3d<lat>!4d<lon>` takes priority over viewport center `@lat,lon`!
    if let Some(p3) = raw.find("!3d") {
        let after3 = &raw[p3 + 3..];
        let lat_s = after3.split(['!', '/', '?', '&', '#']).next().unwrap_or("");
        if let Some(p4_rel) = after3.find("!4d") {
            let after4 = &after3[p4_rel + 3..];
            let lon_s = after4.split(['!', '/', '?', '&', '#']).next().unwrap_or("");
            if let (Ok(lat), Ok(lon)) = (lat_s.parse::<f64>(), lon_s.parse::<f64>()) {
                if valid_lat_lon(lat, lon) {
                    return Some(DirectLocation {
                        lat,
                        lon,
                        kind: "map_url",
                        label: format!("{lat:.6}, {lon:.6}"),
                        bbox: None,
                        polygon: None,
                        zoom: url_zoom.or(Some(16.0)),
                    });
                }
            }
        }
    }

    if let Some((lat, lon)) = at_coords {
        return Some(DirectLocation {
            lat,
            lon,
            kind: "map_url",
            label: format!("{lat:.6}, {lon:.6}"),
            bbox: None,
            polygon: None,
            zoom: url_zoom.or(Some(15.0)),
        });
    }

    // Query params: `ll=`, `sll=`, `q=`, `query=`, `coordinate=`, `mlat=`/`mlon=`, `cp=lat~lon`
    if let Some(qpos) = raw.find('?') {
        let qs = raw[qpos + 1..].split('#').next().unwrap_or("");
        let mut mlat: Option<f64> = None;
        let mut mlon: Option<f64> = None;
        let mut pair: Option<(f64, f64)> = None;
        for kv in qs.split('&') {
            let Some((k, v_raw)) = kv.split_once('=') else {
                continue;
            };
            let v = percent_decode_simple(v_raw);
            let kl = k.to_ascii_lowercase();
            match kl.as_str() {
                "z" | "zoom" | "lvl" => {
                    if let Ok(z) = v.parse::<f64>() {
                        if z.is_finite() {
                            url_zoom = Some(z.clamp(1.0, 20.0));
                        }
                    }
                }
                "mlat" | "lat" => {
                    mlat = v.parse::<f64>().ok();
                }
                "mlon" | "lon" | "lng" => {
                    mlon = v.parse::<f64>().ok();
                }
                "ll" | "sll" | "q" | "query" | "coordinate" | "center" => {
                    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
                    if parts.len() == 2 {
                        if let (Ok(la), Ok(lo)) =
                            (parts[0].parse::<f64>(), parts[1].parse::<f64>())
                        {
                            if valid_lat_lon(la, lo) {
                                pair = Some((la, lo));
                            }
                        }
                    }
                }
                "cp" => {
                    let parts: Vec<&str> = v.split('~').map(str::trim).collect();
                    if parts.len() == 2 {
                        if let (Ok(la), Ok(lo)) =
                            (parts[0].parse::<f64>(), parts[1].parse::<f64>())
                        {
                            if valid_lat_lon(la, lo) {
                                pair = Some((la, lo));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some((lat, lon)) = pair.or_else(|| mlat.zip(mlon).filter(|&(a, b)| valid_lat_lon(a, b)))
        {
            return Some(DirectLocation {
                lat,
                lon,
                kind: "map_url",
                label: format!("{lat:.6}, {lon:.6}"),
                bbox: None,
                polygon: None,
                zoom: url_zoom.or(Some(16.0)),
            });
        }
    }

    None
}

fn percent_decode_simple(s: &str) -> String {
    s.replace("%2C", ",")
        .replace("%2c", ",")
        .replace("%20", " ")
        .replace('+', " ")
        .replace("%7E", "~")
        .replace("%7e", "~")
}

// ---------------------------------------------------------------------------
// 7. DMS / DDM Coordinates (`37°46'29.6"N 122°25'09.8"W`, `45°27.66'N 73°45.01'W`)
// ---------------------------------------------------------------------------

fn parse_dms_ddm(raw: &str) -> Option<DirectLocation> {
    // Must contain either degree/minute/second punctuation OR both N/S and E/W markers.
    let has_dms_punct = raw.contains('°')
        || raw.contains('\'')
        || raw.contains('′')
        || raw.contains('"')
        || raw.contains('″')
        || raw.contains('’')
        || raw.contains('”');
    let upper = raw.to_ascii_uppercase();
    let has_ns = upper.contains('N') || upper.contains('S');
    let has_ew = upper.contains('E') || upper.contains('W');
    if !has_dms_punct && !(has_ns && has_ew) {
        return None;
    }

    // Tokenize into signed/unsigned numbers and hemisphere letters (N/S/E/W).
    // Reject unexpected alphabetic words (so street addresses like "5th St N" never match!).
    let mut items: Vec<DmsTok> = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    let mut saw_dms_unit = false;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')') {
            i += 1;
            continue;
        }
        if matches!(c, '°' | '\'' | '′' | '’' | '"' | '″' | '”') {
            saw_dms_unit = true;
            i += 1;
            continue;
        }
        if c.is_ascii_digit()
            || ((c == '-' || c == '+')
                && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit()))
        {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let num_s: String = chars[start..i].iter().collect();
            let v: f64 = num_s.parse().ok()?;
            if !v.is_finite() {
                return None;
            }
            items.push(DmsTok::Num(v));
            continue;
        }
        if c.is_ascii_alphabetic() {
            let cu = c.to_ascii_uppercase();
            // Reject multi-letter words (e.g. "North", "Street", "Rd").
            let next_is_alpha = chars.get(i + 1).is_some_and(|n| n.is_ascii_alphabetic());
            if matches!(cu, 'D' | 'M' | 'S')
                && items.last().is_some_and(|t| matches!(t, DmsTok::Num(_)))
            {
                // `'S'` can be seconds (`29.6sW`) or South (`29.6"S`)!
                if cu == 'S'
                    && (!chars
                        .get(i + 1)
                        .is_some_and(|n| matches!(n.to_ascii_uppercase(), 'N' | 'S' | 'E' | 'W')))
                {
                    if next_is_alpha {
                        return None;
                    }
                    items.push(DmsTok::Hemi('S'));
                } else {
                    saw_dms_unit = true;
                }
                i += 1;
                continue;
            }
            if next_is_alpha {
                return None;
            }
            if matches!(cu, 'N' | 'S' | 'E' | 'W') {
                items.push(DmsTok::Hemi(cu));
                i += 1;
                continue;
            }
            return None;
        }
        return None;
    }

    // Must have 4..=6 numeric components (2+2 for DDM, 3+3 for DMS, or 2+3 / 3+2 mixed).
    let num_count = items.iter().filter(|t| matches!(t, DmsTok::Num(_))).count();
    if !(4..=6).contains(&num_count) {
        return None;
    }
    // Require either DMS punctuation/unit letters OR explicit N/S + E/W hemispheres.
    if !saw_dms_unit && !(has_ns && has_ew) {
        return None;
    }

    // Partition into latitude and longitude halves.
    let (lat_part, lon_part) = split_dms_halves(&items)?;
    let (lat, lat_h) = eval_dms_half(lat_part)?;
    let (lon, lon_h) = eval_dms_half(lon_part)?;

    if matches!(lat_h, Some('E' | 'W')) || matches!(lon_h, Some('N' | 'S')) {
        return None;
    }
    if !valid_lat_lon(lat, lon) {
        return None;
    }

    Some(DirectLocation {
        lat,
        lon,
        kind: "dms",
        label: format!("{lat:.6}, {lon:.6}"),
        bbox: None,
        polygon: None,
        zoom: Some(16.0),
    })
}

#[derive(Clone, Copy, Debug)]
enum DmsTok {
    Num(f64),
    Hemi(char),
}

fn split_dms_halves(items: &[DmsTok]) -> Option<(&[DmsTok], &[DmsTok])> {
    // Case A: Trailing hemisphere on first half (`... N ... W`).
    if let Some(pos) = items
        .iter()
        .position(|t| matches!(t, DmsTok::Hemi('N' | 'S')))
    {
        if pos > 0 && pos + 1 < items.len() {
            return Some((&items[..=pos], &items[pos + 1..]));
        }
        // Case B: Leading hemisphere on both halves (`N 37 46 29.6 W 122 25 09.8`).
        if pos == 0 {
            if let Some(ew_pos) = items
                .iter()
                .position(|t| matches!(t, DmsTok::Hemi('E' | 'W')))
            {
                if ew_pos >= 2 && ew_pos + 1 < items.len() {
                    return Some((&items[..ew_pos], &items[ew_pos..]));
                }
            }
        }
    }
    // Case C: No hemisphere letters (e.g., `37°46'29.6" -122°25'09.8"`): even split.
    if items.len() % 2 == 0 {
        let mid = items.len() / 2;
        return Some((&items[..mid], &items[mid..]));
    }
    None
}

fn eval_dms_half(part: &[DmsTok]) -> Option<(f64, Option<char>)> {
    let mut hemi: Option<char> = None;
    let mut nums: Vec<f64> = Vec::with_capacity(3);
    for &t in part {
        match t {
            DmsTok::Hemi(h) => {
                if hemi.is_some() {
                    return None;
                }
                hemi = Some(h);
            }
            DmsTok::Num(v) => nums.push(v),
        }
    }
    if !(2..=3).contains(&nums.len()) {
        return None;
    }
    let deg = nums[0];
    let min = nums[1];
    let sec = nums.get(2).copied().unwrap_or(0.0);
    if min < 0.0 || min >= 60.0 || sec < 0.0 || sec >= 60.0 {
        return None;
    }
    let sign = if deg < 0.0 { -1.0 } else { 1.0 };
    let mut dd = deg.abs() + min / 60.0 + sec / 3600.0;
    dd *= sign;
    if matches!(hemi, Some('S' | 'W')) && dd > 0.0 {
        dd = -dd;
    }
    Some((dd, hemi))
}

// ---------------------------------------------------------------------------
// 8. Bidirectional Spatial Encoder: `(lat, lon)` -> S2, H3, Geohash, Plus Code,
//    Slippy Tile, Quadkey, DMS, WKT, `geo:` URI (0 I/O, ~10 µs)
// ---------------------------------------------------------------------------

/// Multi-index spatial representation of a WGS84 `(lat, lon)` point.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpatialEncoding {
    pub lat: f64,
    pub lon: f64,
    pub s2_l10: String,
    pub s2_l13: String,
    pub s2_l16: String,
    pub s2_l13_hex: String,
    pub s2_l13_u64: String,
    pub h3_r5: String,
    pub h3_r7: String,
    pub h3_r9: String,
    pub geohash_6: String,
    pub geohash_8: String,
    pub plus_code: String,
    pub tile_z12: String,
    pub tile_z14: String,
    pub tile_z16: String,
    pub quadkey_12: String,
    pub dms: String,
    pub wkt: String,
    pub geo_uri: String,
}

/// Encode any valid WGS84 `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles,
/// Quadkey, DMS, WKT, and RFC 5870 `geo:` URI with zero network or index I/O.
pub fn encode_spatial(lat: f64, lon: f64) -> Option<SpatialEncoding> {
    if !valid_lat_lon(lat, lon) {
        return None;
    }
    let s2_leaf = CellId::from_lat_lng(&S2LatLng::from_degrees(lat, lon));
    let s2_10 = s2_leaf.parent_at_level(S2Level::new(10));
    let s2_13 = s2_leaf.parent_at_level(S2Level::new(13));
    let s2_16 = s2_leaf.parent_at_level(S2Level::new(16));

    let h3_ll = H3LatLng::new(lat, lon).ok()?;
    let h3_5 = h3_ll.to_cell(H3Resolution::Five).to_string();
    let h3_7 = h3_ll.to_cell(H3Resolution::Seven).to_string();
    let h3_9 = h3_ll.to_cell(H3Resolution::Nine).to_string();

    let (x12, y12) = lat_lon_to_tile(lat, lon, 12);
    let (x14, y14) = lat_lon_to_tile(lat, lon, 14);
    let (x16, y16) = lat_lon_to_tile(lat, lon, 16);

    Some(SpatialEncoding {
        lat,
        lon,
        s2_l10: s2_10.to_token(),
        s2_l13: s2_13.to_token(),
        s2_l16: s2_16.to_token(),
        s2_l13_hex: format!("0x{:016x}", s2_13.0),
        s2_l13_u64: s2_13.0.to_string(),
        h3_r5: h3_5,
        h3_r7: h3_7,
        h3_r9: h3_9,
        geohash_6: encode_geohash(lat, lon, 6),
        geohash_8: encode_geohash(lat, lon, 8),
        plus_code: encode_plus_code(lat, lon),
        tile_z12: format!("12/{x12}/{y12}"),
        tile_z14: format!("14/{x14}/{y14}"),
        tile_z16: format!("16/{x16}/{y16}"),
        quadkey_12: tile_to_quadkey(12, x12, y12),
        dms: format_dms(lat, lon),
        wkt: format!("POINT({lon:.6} {lat:.6})"),
        geo_uri: format!("geo:{lat:.6},{lon:.6}"),
    })
}

fn encode_geohash(lat: f64, lon: f64, precision: usize) -> String {
    let mut lat_lo = -90.0f64;
    let mut lat_hi = 90.0f64;
    let mut lon_lo = -180.0f64;
    let mut lon_hi = 180.0f64;
    let mut is_lon = true;
    let mut bit = 0u8;
    let mut ch = 0usize;
    let mut out = String::with_capacity(precision);

    while out.len() < precision {
        if is_lon {
            let mid = (lon_lo + lon_hi) * 0.5;
            if lon >= mid {
                ch = (ch << 1) | 1;
                lon_lo = mid;
            } else {
                ch <<= 1;
                lon_hi = mid;
            }
        } else {
            let mid = (lat_lo + lat_hi) * 0.5;
            if lat >= mid {
                ch = (ch << 1) | 1;
                lat_lo = mid;
            } else {
                ch <<= 1;
                lat_hi = mid;
            }
        }
        is_lon = !is_lon;
        bit += 1;
        if bit == 5 {
            out.push(GEOHASH_BASE32[ch] as char);
            bit = 0;
            ch = 0;
        }
    }
    out
}

fn encode_plus_code(lat: f64, lon: f64) -> String {
    const OLC_ALPHA: &[u8; 20] = b"23456789CFGHJMPQRVWX";
    const PAIR_RES: [f64; 5] = [20.0, 1.0, 0.05, 0.0025, 0.000125];
    let mut lat_v = (lat + 90.0).clamp(0.0, 179.999_999_9);
    let mut lon_v = (lon + 180.0).clamp(0.0, 359.999_999_9);
    let mut out = String::with_capacity(11);
    for (idx, &res) in PAIR_RES.iter().enumerate() {
        let dl = ((lat_v / res).floor() as usize).min(19);
        let do_ = ((lon_v / res).floor() as usize).min(19);
        lat_v -= (dl as f64) * res;
        lon_v -= (do_ as f64) * res;
        out.push(OLC_ALPHA[dl] as char);
        out.push(OLC_ALPHA[do_] as char);
        if idx == 3 {
            out.push('+');
        }
    }
    out
}

fn lat_lon_to_tile(lat: f64, lon: f64, z: u32) -> (u32, u32) {
    let lat_c = lat.clamp(-85.05112878, 85.05112878).to_radians();
    let n = (1u64 << z) as f64;
    let x = (((lon + 180.0) / 360.0) * n).floor().clamp(0.0, n - 1.0) as u32;
    let y = (((1.0 - (lat_c.tan() + 1.0 / lat_c.cos()).ln() / std::f64::consts::PI) * 0.5) * n)
        .floor()
        .clamp(0.0, n - 1.0) as u32;
    (x, y)
}

fn tile_to_quadkey(z: u32, x: u32, y: u32) -> String {
    let mut out = String::with_capacity(z as usize);
    for i in (0..z).rev() {
        let mut digit = b'0';
        if (x & (1u32 << i)) != 0 {
            digit += 1;
        }
        if (y & (1u32 << i)) != 0 {
            digit += 2;
        }
        out.push(digit as char);
    }
    out
}

fn format_dms(lat: f64, lon: f64) -> String {
    fn one(v: f64, pos: char, neg: char) -> String {
        let h = if v < 0.0 { neg } else { pos };
        let a = v.abs();
        let d = a.floor() as u32;
        let mf = (a - d as f64) * 60.0;
        let m = mf.floor() as u32;
        let s = (mf - m as f64) * 60.0;
        format!("{d}°{m:02}'{s:04.1}\"{h}")
    }
    format!("{} {}", one(lat, 'N', 'S'), one(lon, 'E', 'W'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_roundtrips_all_spatial_formats() {
        let (lat, lon) = (37.7749, -122.4194);
        let enc = encode_spatial(lat, lon).unwrap();

        let r_s2 = parse_direct_location(&format!("s2:{}", enc.s2_l13)).unwrap();
        assert_eq!(r_s2.kind, "s2");
        assert!((r_s2.lat - lat).abs() < 0.02 && (r_s2.lon - lon).abs() < 0.02);

        let r_h3 = parse_direct_location(&enc.h3_r9).unwrap();
        assert_eq!(r_h3.kind, "h3");
        assert!((r_h3.lat - lat).abs() < 0.01 && (r_h3.lon - lon).abs() < 0.01);

        let r_gh = parse_direct_location(&format!("gh:{}", enc.geohash_8)).unwrap();
        assert_eq!(r_gh.kind, "geohash");
        assert!((r_gh.lat - lat).abs() < 0.001 && (r_gh.lon - lon).abs() < 0.001);

        let r_pc = parse_direct_location(&enc.plus_code).unwrap();
        assert_eq!(r_pc.kind, "plus_code");
        assert!((r_pc.lat - lat).abs() < 0.001 && (r_pc.lon - lon).abs() < 0.001);

        let r_tile = parse_direct_location(&enc.tile_z14).unwrap();
        assert_eq!(r_tile.kind, "tile");
        assert!((r_tile.lat - lat).abs() < 0.03 && (r_tile.lon - lon).abs() < 0.03);

        let r_qk = parse_direct_location(&format!("qk:{}", enc.quadkey_12)).unwrap();
        assert_eq!(r_qk.kind, "quadkey");
        assert!((r_qk.lat - lat).abs() < 0.1 && (r_qk.lon - lon).abs() < 0.1);

        let r_dms = parse_direct_location(&enc.dms).unwrap();
        assert_eq!(r_dms.kind, "dms");
        assert!((r_dms.lat - lat).abs() < 0.001 && (r_dms.lon - lon).abs() < 0.001);

        let r_wkt = parse_direct_location(&enc.wkt).unwrap();
        assert_eq!(r_wkt.kind, "wkt");
        assert!((r_wkt.lat - lat).abs() < 1e-5 && (r_wkt.lon - lon).abs() < 1e-5);

        let r_geo = parse_direct_location(&enc.geo_uri).unwrap();
        assert_eq!(r_geo.kind, "geo_uri");
        assert!((r_geo.lat - lat).abs() < 1e-5 && (r_geo.lon - lon).abs() < 1e-5);
    }

    #[test]
    fn parses_s2_tokens_hex_and_u64() {
        // Explicit prefixed S2 token for San Francisco
        let a = parse_direct_location("s2:80858014").unwrap();
        assert_eq!(a.kind, "s2");
        assert!((a.lat - 37.77).abs() < 0.1, "lat={}", a.lat);
        assert!((a.lon - (-122.42)).abs() < 0.1, "lon={}", a.lon);
        assert!(a.bbox.is_some());
        assert_eq!(a.polygon.as_ref().unwrap().len(), 5);

        // Bare 0x64-bit hex S2 CellId
        let b = parse_direct_location("0x8085801400000000").unwrap();
        assert_eq!(b.kind, "s2");
        assert!((b.lat - a.lat).abs() < 1e-6);

        // Bare 16-char hex S2 CellId
        let c = parse_direct_location("8085801400000000").unwrap();
        assert_eq!(c.kind, "s2");
        assert!((c.lat - a.lat).abs() < 1e-6);

        // Bare 19-digit decimal u64 S2 CellId
        let raw_u64 = 0x8085801400000000u64.to_string();
        let d = parse_direct_location(&raw_u64).unwrap();
        assert_eq!(d.kind, "s2");
        assert!((d.lat - a.lat).abs() < 1e-6);

        // Bare mixed-hex S2 token (NYC / Manhattan)
        let e = parse_direct_location("89c259c").unwrap();
        assert_eq!(e.kind, "s2");
        assert!((e.lat - 40.75).abs() < 0.2, "lat={}", e.lat);
        assert!((e.lon - (-73.98)).abs() < 0.2, "lon={}", e.lon);
    }

    #[test]
    fn parses_h3_indices() {
        // San Francisco H3 res-9 cell
        let a = parse_direct_location("8928308280fffff").unwrap();
        assert_eq!(a.kind, "h3");
        assert!((a.lat - 37.77).abs() < 0.05, "lat={}", a.lat);
        assert!((a.lon - (-122.42)).abs() < 0.05, "lon={}", a.lon);
        assert!(a.bbox.is_some());
        assert_eq!(a.polygon.as_ref().unwrap().len(), 7); // 6 hex vertices + close

        // Explicit prefixed H3
        let b = parse_direct_location("h3:8928308280fffff").unwrap();
        assert_eq!(b.kind, "h3");
        assert!((b.lat - a.lat).abs() < 1e-6);
    }

    #[test]
    fn parses_tiles_quadkeys_geohash_and_plus_codes() {
        let tile = parse_direct_location("14/2620/6331").unwrap();
        assert_eq!(tile.kind, "tile");
        assert!((tile.lat - 37.77).abs() < 0.05, "lat={}", tile.lat);
        assert!((tile.lon - (-122.42)).abs() < 0.05, "lon={}", tile.lon);
        assert!(tile.bbox.is_some());
        assert_eq!(tile.zoom, Some(14.0));

        let qk = parse_direct_location("qk:0230102033").unwrap();
        assert_eq!(qk.kind, "quadkey");
        assert!(qk.bbox.is_some());

        let gh = parse_direct_location("gh:9q8yyk8").unwrap();
        assert_eq!(gh.kind, "geohash");
        assert!((gh.lat - 37.775).abs() < 0.01, "lat={}", gh.lat);
        assert!((gh.lon - (-122.419)).abs() < 0.01, "lon={}", gh.lon);
        assert!(gh.bbox.is_some());

        let pc = parse_direct_location("849VCWC8+R9").unwrap();
        assert_eq!(pc.kind, "plus_code");
        assert!((pc.lat - 37.4220).abs() < 0.002);
        assert!(pc.bbox.is_some());
        assert_eq!(pc.polygon.as_ref().unwrap().len(), 5);
    }

    #[test]
    fn parses_dms_ddm_wkt_geo_uri_and_map_urls() {
        let dms = parse_direct_location(r#"37°46'29.6"N 122°25'09.8"W"#).unwrap();
        assert_eq!(dms.kind, "dms");
        assert!((dms.lat - 37.77489).abs() < 0.001, "lat={}", dms.lat);
        assert!((dms.lon - (-122.41939)).abs() < 0.001, "lon={}", dms.lon);

        let ddm = parse_direct_location("45°27.66'N 73°45.01'W").unwrap();
        assert_eq!(ddm.kind, "dms");
        assert!((ddm.lat - 45.461).abs() < 0.002, "lat={}", ddm.lat);
        assert!((ddm.lon - (-73.75017)).abs() < 0.002, "lon={}", ddm.lon);

        let wkt = parse_direct_location("SRID=4326;POINT(-122.4194 37.7749)").unwrap();
        assert_eq!(wkt.kind, "wkt");
        assert!((wkt.lat - 37.7749).abs() < 1e-6);
        assert!((wkt.lon - (-122.4194)).abs() < 1e-6);

        let geo_u = parse_direct_location("geo:37.7749,-122.4194?z=15").unwrap();
        assert_eq!(geo_u.kind, "geo_uri");
        assert_eq!(geo_u.zoom, Some(15.0));

        let gmaps = parse_direct_location(
            "https://www.google.com/maps/place/SF/@37.7749,-122.4194,15z/data=!3m1!4b1!4m6!3d37.7755!4d-122.4188",
        )
        .unwrap();
        assert_eq!(gmaps.kind, "map_url");
        assert!((gmaps.lat - 37.7755).abs() < 1e-6);
        assert!((gmaps.lon - (-122.4188)).abs() < 1e-6);
        assert_eq!(gmaps.zoom, Some(15.0));

        let osm = parse_direct_location("https://www.openstreetmap.org/#map=16/45.5017/-73.5673")
            .unwrap();
        assert_eq!(osm.kind, "map_url");
        assert!((osm.lat - 45.5017).abs() < 1e-6);
        assert_eq!(osm.zoom, Some(16.0));

        let apple = parse_direct_location("https://maps.apple.com/?ll=51.5034,-0.1276&z=17").unwrap();
        assert_eq!(apple.kind, "map_url");
        assert!((apple.lat - 51.5034).abs() < 1e-6);
        assert_eq!(apple.zoom, Some(17.0));
    }

    #[test]
    fn never_false_triggers_on_addresses_postcodes_or_airports() {
        for q in [
            "4865 Mission St",
            "2750 Middlefield Rd",
            "10 Downing Street, London",
            "94112",
            "01310-200",
            "01310200", // 8-digit Brazilian CEP without hyphen!
            "10101010", // 8-digit plain integer!
            "H3B 2Y5",
            "H3B2Y5",
            "1012 JS",
            "1012JS",
            "SW1A 2AA",
            "EC1A1BB", // 7-char UK postcode made entirely of hex chars!
            "yul",
            "yqb",
            "California",
            "France",
            "facade",
            "defaced",
            "04/12/2026",
            "5th St N",
            "123 N Main St",
        ] {
            assert!(
                parse_direct_location(q).is_none(),
                "unexpected direct match for {q:?}: {:?}",
                parse_direct_location(q)
            );
        }
    }
}
