//! Compact standard little-endian WKB (Well-Known Binary) encoder/decoder for `geo::Geometry<f64>`.
//! Supports Point, LineString, Polygon, MultiLineString, and MultiPolygon.

use geo::{Coord, Geometry, LineString, MultiLineString, MultiPolygon, Point, Polygon};

use crate::SpatialError;

const WKB_LE: u8 = 1;
const TYPE_POINT: u32 = 1;
const TYPE_LINESTRING: u32 = 2;
const TYPE_POLYGON: u32 = 3;
const TYPE_MULTILINESTRING: u32 = 5;
const TYPE_MULTIPOLYGON: u32 = 6;

pub fn encode_wkb(geom: &Geometry<f64>) -> Vec<u8> {
    let mut buf = Vec::new();
    write_geom(geom, &mut buf);
    buf
}

fn write_geom(geom: &Geometry<f64>, buf: &mut Vec<u8>) {
    match geom {
        Geometry::Point(p) => {
            buf.push(WKB_LE);
            buf.extend_from_slice(&TYPE_POINT.to_le_bytes());
            buf.extend_from_slice(&p.x().to_le_bytes());
            buf.extend_from_slice(&p.y().to_le_bytes());
        }
        Geometry::LineString(ls) => {
            buf.push(WKB_LE);
            buf.extend_from_slice(&TYPE_LINESTRING.to_le_bytes());
            write_coords(&ls.0, buf);
        }
        Geometry::Polygon(poly) => {
            buf.push(WKB_LE);
            buf.extend_from_slice(&TYPE_POLYGON.to_le_bytes());
            write_polygon_body(poly, buf);
        }
        Geometry::MultiLineString(mls) => {
            buf.push(WKB_LE);
            buf.extend_from_slice(&TYPE_MULTILINESTRING.to_le_bytes());
            buf.extend_from_slice(&(mls.0.len() as u32).to_le_bytes());
            for ls in &mls.0 {
                buf.push(WKB_LE);
                buf.extend_from_slice(&TYPE_LINESTRING.to_le_bytes());
                write_coords(&ls.0, buf);
            }
        }
        Geometry::MultiPolygon(mp) => {
            buf.push(WKB_LE);
            buf.extend_from_slice(&TYPE_MULTIPOLYGON.to_le_bytes());
            buf.extend_from_slice(&(mp.0.len() as u32).to_le_bytes());
            for poly in &mp.0 {
                buf.push(WKB_LE);
                buf.extend_from_slice(&TYPE_POLYGON.to_le_bytes());
                write_polygon_body(poly, buf);
            }
        }
        _ => {
            // Fallback: encode bounding centroid as a Point
            use geo::Centroid;
            if let Some(c) = geom.centroid() {
                write_geom(&Geometry::Point(c), buf);
            }
        }
    }
}

fn write_polygon_body(poly: &Polygon<f64>, buf: &mut Vec<u8>) {
    let n_rings = 1 + poly.interiors().len();
    buf.extend_from_slice(&(n_rings as u32).to_le_bytes());
    write_coords(&poly.exterior().0, buf);
    for ring in poly.interiors() {
        write_coords(&ring.0, buf);
    }
}

fn write_coords(coords: &[Coord<f64>], buf: &mut Vec<u8>) {
    buf.extend_from_slice(&(coords.len() as u32).to_le_bytes());
    for c in coords {
        buf.extend_from_slice(&c.x.to_le_bytes());
        buf.extend_from_slice(&c.y.to_le_bytes());
    }
}

pub fn decode_wkb(bytes: &[u8]) -> Result<Geometry<f64>, SpatialError> {
    let mut cur = Cursor { bytes, pos: 0 };
    read_geom(&mut cur)
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn read_u8(&mut self) -> Result<u8, SpatialError> {
        if self.pos >= self.bytes.len() {
            return Err(SpatialError::InvalidWkb("unexpected EOF".into()));
        }
        let v = self.bytes[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn read_u32(&mut self, le: bool) -> Result<u32, SpatialError> {
        if self.pos + 4 > self.bytes.len() {
            return Err(SpatialError::InvalidWkb("unexpected EOF reading u32".into()));
        }
        let arr: [u8; 4] = self.bytes[self.pos..self.pos + 4].try_into().unwrap();
        self.pos += 4;
        Ok(if le {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        })
    }

    fn read_f64(&mut self, le: bool) -> Result<f64, SpatialError> {
        if self.pos + 8 > self.bytes.len() {
            return Err(SpatialError::InvalidWkb("unexpected EOF reading f64".into()));
        }
        let arr: [u8; 8] = self.bytes[self.pos..self.pos + 8].try_into().unwrap();
        self.pos += 8;
        Ok(if le {
            f64::from_le_bytes(arr)
        } else {
            f64::from_be_bytes(arr)
        })
    }

    fn read_coords(&mut self, le: bool) -> Result<Vec<Coord<f64>>, SpatialError> {
        let n = self.read_u32(le)? as usize;
        let mut coords = Vec::with_capacity(n.min(100_000));
        for _ in 0..n {
            let x = self.read_f64(le)?;
            let y = self.read_f64(le)?;
            coords.push(Coord { x, y });
        }
        Ok(coords)
    }
}

fn read_geom(cur: &mut Cursor<'_>) -> Result<Geometry<f64>, SpatialError> {
    let le = cur.read_u8()? == WKB_LE;
    let gtype = cur.read_u32(le)? & 0xFFFF;
    match gtype {
        TYPE_POINT => {
            let x = cur.read_f64(le)?;
            let y = cur.read_f64(le)?;
            Ok(Geometry::Point(Point::new(x, y)))
        }
        TYPE_LINESTRING => {
            let coords = cur.read_coords(le)?;
            Ok(Geometry::LineString(LineString::new(coords)))
        }
        TYPE_POLYGON => Ok(Geometry::Polygon(read_polygon_body(cur, le)?)),
        TYPE_MULTILINESTRING => {
            let n = cur.read_u32(le)? as usize;
            let mut lines = Vec::with_capacity(n);
            for _ in 0..n {
                if let Geometry::LineString(ls) = read_geom(cur)? {
                    lines.push(ls);
                }
            }
            Ok(Geometry::MultiLineString(MultiLineString::new(lines)))
        }
        TYPE_MULTIPOLYGON => {
            let n = cur.read_u32(le)? as usize;
            let mut polys = Vec::with_capacity(n);
            for _ in 0..n {
                if let Geometry::Polygon(p) = read_geom(cur)? {
                    polys.push(p);
                }
            }
            Ok(Geometry::MultiPolygon(MultiPolygon::new(polys)))
        }
        other => Err(SpatialError::InvalidWkb(format!("unsupported WKB type {other}"))),
    }
}

fn read_polygon_body(cur: &mut Cursor<'_>, le: bool) -> Result<Polygon<f64>, SpatialError> {
    let n_rings = cur.read_u32(le)? as usize;
    if n_rings == 0 {
        return Ok(Polygon::new(LineString::new(vec![]), vec![]));
    }
    let ext = LineString::new(cur.read_coords(le)?);
    let mut ints = Vec::with_capacity(n_rings - 1);
    for _ in 1..n_rings {
        ints.push(LineString::new(cur.read_coords(le)?));
    }
    Ok(Polygon::new(ext, ints))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wkb_roundtrip_linestring_and_polygon() {
        let ls = Geometry::LineString(LineString::from(vec![(-122.4, 37.7), (-122.41, 37.72)]));
        let bytes = encode_wkb(&ls);
        assert_eq!(decode_wkb(&bytes).unwrap(), ls);

        let poly = Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (-122.5, 37.7),
                (-122.4, 37.7),
                (-122.4, 37.8),
                (-122.5, 37.7),
            ]),
            vec![],
        ));
        let pbytes = encode_wkb(&poly);
        assert_eq!(decode_wkb(&pbytes).unwrap(), poly);
    }
}
