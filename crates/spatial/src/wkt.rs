//! Lightweight pure-Rust WKT parser for POLYGON and MULTIPOLYGON geometries
//! (used to ingest parcel CSVs like DataSF's Parcels export with zero extra dependencies).

use geo::{Coord, Geometry, LineString, MultiLineString, MultiPolygon, Point, Polygon};

/// Parse any WKT `POINT`, `LINESTRING`, `MULTILINESTRING`, `POLYGON`, or `MULTIPOLYGON`
/// string into `geo::Geometry<f64>`.
pub fn parse_wkt(raw: &str) -> Option<Geometry<f64>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let upper = s.to_ascii_uppercase();
    if upper.starts_with("POLYGON") || upper.starts_with("MULTIPOLYGON") {
        return parse_wkt_polygon(s);
    }
    if let Some(rest) = strip_prefix_ci(s, &upper, "MULTILINESTRING") {
        let inner = strip_outer_parens(rest.trim())?;
        let mut lines = Vec::new();
        for g in split_top_level_groups(inner) {
            if let Some(ls) = parse_coord_line(g) {
                lines.push(ls);
            }
        }
        if lines.is_empty() {
            None
        } else if lines.len() == 1 {
            Some(Geometry::LineString(lines.into_iter().next().unwrap()))
        } else {
            Some(Geometry::MultiLineString(MultiLineString::new(lines)))
        }
    } else if let Some(rest) = strip_prefix_ci(s, &upper, "LINESTRING") {
        let inner = strip_outer_parens(rest.trim())?;
        Some(Geometry::LineString(parse_coord_line(inner)?))
    } else if let Some(rest) = strip_prefix_ci(s, &upper, "POINT") {
        let inner = strip_outer_parens(rest.trim())?;
        let mut nums = inner.split_whitespace();
        let x: f64 = nums.next()?.parse().ok()?;
        let y: f64 = nums.next()?.parse().ok()?;
        if x.is_finite() && y.is_finite() {
            Some(Geometry::Point(Point::new(x, y)))
        } else {
            None
        }
    } else {
        None
    }
}

fn parse_coord_line(s: &str) -> Option<LineString<f64>> {
    let mut coords = Vec::new();
    for pt_str in s.split(',') {
        let mut nums = pt_str.split_whitespace();
        let x: f64 = nums.next()?.parse().ok()?;
        let y: f64 = nums.next()?.parse().ok()?;
        if x.is_finite() && y.is_finite() {
            coords.push(Coord { x, y });
        }
    }
    if coords.len() >= 2 {
        Some(LineString::new(coords))
    } else {
        None
    }
}

/// Parse a WKT `POLYGON (...)` or `MULTIPOLYGON (...)` string into `geo::Geometry<f64>`.
pub fn parse_wkt_polygon(raw: &str) -> Option<Geometry<f64>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let upper = s.to_ascii_uppercase();
    if let Some(rest) = strip_prefix_ci(s, &upper, "MULTIPOLYGON") {
        let inner = strip_outer_parens(rest.trim())?;
        let polys = parse_polygon_list(inner)?;
        if polys.is_empty() {
            None
        } else if polys.len() == 1 {
            Some(Geometry::Polygon(polys.into_iter().next().unwrap()))
        } else {
            Some(Geometry::MultiPolygon(MultiPolygon::new(polys)))
        }
    } else if let Some(rest) = strip_prefix_ci(s, &upper, "POLYGON") {
        let inner = strip_outer_parens(rest.trim())?;
        let poly = parse_rings(inner)?;
        Some(Geometry::Polygon(poly))
    } else {
        None
    }
}

fn strip_prefix_ci<'a>(orig: &'a str, upper: &str, kw: &str) -> Option<&'a str> {
    if upper.starts_with(kw) {
        let rest = &orig[kw.len()..];
        // Handle optional Z / M / ZM qualifiers
        let r_trim = rest.trim_start();
        let r_up = r_trim.to_ascii_uppercase();
        if r_up.starts_with("ZM") {
            Some(&r_trim[2..])
        } else if r_up.starts_with('Z') || r_up.starts_with('M') {
            Some(&r_trim[1..])
        } else {
            Some(r_trim)
        }
    } else {
        None
    }
}

fn strip_outer_parens(s: &str) -> Option<&str> {
    let s = s.trim();
    if s.starts_with('(') && s.ends_with(')') && s.len() >= 2 {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

/// Split top-level parenthesized groups inside `(...)`, e.g. `((...)), ((...))`.
fn split_top_level_groups(s: &str) -> Vec<&str> {
    let mut groups = Vec::new();
    let mut depth = 0i32;
    let mut start = None;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(st) = start.take() {
                        groups.push(&s[st + 1..idx]);
                    }
                }
            }
            _ => {}
        }
    }
    groups
}

fn parse_polygon_list(s: &str) -> Option<Vec<Polygon<f64>>> {
    let mut polys = Vec::new();
    for poly_str in split_top_level_groups(s) {
        if let Some(p) = parse_rings(poly_str) {
            polys.push(p);
        }
    }
    Some(polys)
}

fn parse_rings(s: &str) -> Option<Polygon<f64>> {
    let ring_strs = split_top_level_groups(s);
    let mut iter = ring_strs.into_iter().filter_map(parse_coord_ring);
    let exterior = iter.next()?;
    let interiors: Vec<LineString<f64>> = iter.collect();
    Some(Polygon::new(exterior, interiors))
}

fn parse_coord_ring(s: &str) -> Option<LineString<f64>> {
    let mut coords = Vec::new();
    for pt_str in s.split(',') {
        let mut nums = pt_str.split_whitespace();
        let x: f64 = nums.next()?.parse().ok()?;
        let y: f64 = nums.next()?.parse().ok()?;
        if x.is_finite() && y.is_finite() {
            coords.push(Coord { x, y });
        }
    }
    if coords.len() < 3 {
        return None;
    }
    if coords.first() != coords.last() {
        coords.push(coords[0]);
    }
    Some(LineString::new(coords))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_polygon_and_multipolygon_wkt() {
        let p = parse_wkt_polygon("POLYGON ((-122.4 37.7, -122.3 37.7, -122.3 37.8, -122.4 37.7))");
        assert!(matches!(p, Some(Geometry::Polygon(_))));

        let mp = parse_wkt_polygon(
            "MULTIPOLYGON (((-122.4 37.7, -122.3 37.7, -122.3 37.8, -122.4 37.7)), ((-122.5 37.7, -122.45 37.7, -122.45 37.8, -122.5 37.7)))",
        );
        assert!(matches!(mp, Some(Geometry::MultiPolygon(_))));
    }
}
