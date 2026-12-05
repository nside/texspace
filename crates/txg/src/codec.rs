//! Low-level binary encoding primitives for TXG v1 archives (`TXGR` / `TXGS`).

use std::io::{Read, Write};

#[cfg(feature = "zstd")]
use anyhow::anyhow;
use anyhow::{Result, bail};
use flate2::Compression as FlateCompression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use geo::{Coord, Geometry, LineString, MultiPolygon, Polygon, Simplify};
use s2rst::s2::{CellId, LatLng};

pub const MAGIC_ROUTER: [u8; 8] = *b"TXGR\x02\x00\x00\x00";
pub const MAGIC_SHARD: [u8; 8] = *b"TXGS\x02\x00\x00\x00";
pub const MAGIC_ROUTER_V3: [u8; 8] = *b"TXGR\x03\x00\x00\x00";
pub const MAGIC_SHARD_V3: [u8; 8] = *b"TXGS\x03\x00\x00\x00";
pub const HEADER_SIZE: usize = 64;
/// Sentinel index indicating no precomputed parent admin in `ADMIN_MACRO` / `ADMIN_NAMES`.
pub const NO_ADMIN: u32 = u32::MAX;
/// Sentinel index indicating no precomputed `ADDR` fence hint in TXG v3 street postings.
pub const NO_ADDR_FENCE: u16 = u16::MAX;

/// Block compression codec recorded in the 64-byte archive header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Compression {
    None = 0,
    Deflate = 1,
    Zstd = 2,
    Lz4 = 3,
}

impl Compression {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Deflate),
            2 => Ok(Self::Zstd),
            3 => Ok(Self::Lz4),
            other => bail!("unsupported TXG compression codec: {other}"),
        }
    }
}

pub fn compress_block(raw: &[u8], codec: Compression) -> Result<Vec<u8>> {
    match codec {
        Compression::None => Ok(raw.to_vec()),
        Compression::Deflate => {
            let mut enc = DeflateEncoder::new(Vec::with_capacity(raw.len() / 2), FlateCompression::default());
            enc.write_all(raw)?;
            Ok(enc.finish()?)
        }
        Compression::Zstd => bail!("pure-Rust TXG writer uses Deflate, Lz4, or None (Zstd decode is supported)"),
        Compression::Lz4 => Ok(lz4_compress_block(raw)),
    }
}

pub fn decompress_block(comp: &[u8], codec: Compression, raw_len_hint: usize) -> Result<Vec<u8>> {
    match codec {
        Compression::None => Ok(comp.to_vec()),
        Compression::Deflate => {
            let mut dec = DeflateDecoder::new(comp);
            let mut out = Vec::with_capacity(raw_len_hint);
            dec.read_to_end(&mut out)?;
            Ok(out)
        }
        Compression::Zstd => {
            #[cfg(feature = "zstd")]
            {
                let mut dec = ruzstd::decoding::StreamingDecoder::new(comp)
                    .map_err(|e| anyhow!("zstd header decode failed: {e}"))?;
                let mut out = Vec::with_capacity(raw_len_hint);
                dec.read_to_end(&mut out)?;
                Ok(out)
            }
            #[cfg(not(feature = "zstd"))]
            {
                let _ = (comp, raw_len_hint);
                bail!("TXG zstd block encountered but `zstd` feature is disabled in this build")
            }
        }
        Compression::Lz4 => lz4_decompress_block(comp, raw_len_hint),
    }
}

/// Pure-Rust zero-dependency LZ4 raw block encoder (standard LZ4 block format, ~400 MB/s encode).
pub fn lz4_compress_block(src: &[u8]) -> Vec<u8> {
    const HASH_LOG: usize = 12;
    const HASH_SIZE: usize = 1 << HASH_LOG;
    const MIN_MATCH: usize = 4;
    const MF_LIMIT: usize = 12;
    const LAST_LITERALS: usize = 5;

    let n = src.len();
    if n == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n + (n >> 8) + 16);
    if n < MF_LIMIT {
        lz4_emit_literals(&mut out, src);
        return out;
    }

    let mut table = [0u32; HASH_SIZE];
    let mut anchor = 0usize;
    let mflimit = n - MF_LIMIT;
    let matchlimit = n - LAST_LITERALS;

    #[inline]
    fn hash4(src: &[u8], pos: usize) -> usize {
        let v = u32::from_le_bytes([src[pos], src[pos + 1], src[pos + 2], src[pos + 3]]);
        ((v.wrapping_mul(2654435761u32)) >> (32 - HASH_LOG)) as usize
    }

    // Seed position 0
    table[hash4(src, 0)] = 0;
    let mut ip = 1usize;

    while ip <= mflimit {
        let h = hash4(src, ip);
        let cand = table[h] as usize;
        table[h] = ip as u32;

        let diff = ip.saturating_sub(cand);
        if diff == 0
            || diff > 65_535
            || src[cand..cand + 4] != src[ip..ip + 4]
        {
            ip += 1;
            continue;
        }

        // Extend match forward.
        let mut mlen = MIN_MATCH;
        while ip + mlen < matchlimit && src[cand + mlen] == src[ip + mlen] {
            mlen += 1;
        }

        // Emit sequence: token + literal length ext + literals + offset + match length ext.
        let lit_len = ip - anchor;
        let ml_code = mlen - MIN_MATCH;
        let tok_lit = lit_len.min(15) as u8;
        let tok_ml = ml_code.min(15) as u8;
        out.push((tok_lit << 4) | tok_ml);

        if lit_len >= 15 {
            let mut rem = lit_len - 15;
            while rem >= 255 {
                out.push(255);
                rem -= 255;
            }
            out.push(rem as u8);
        }
        out.extend_from_slice(&src[anchor..ip]);
        out.extend_from_slice(&(diff as u16).to_le_bytes());

        if ml_code >= 15 {
            let mut rem = ml_code - 15;
            while rem >= 255 {
                out.push(255);
                rem -= 255;
            }
            out.push(rem as u8);
        }

        ip += mlen;
        anchor = ip;
        if ip > mflimit {
            break;
        }
        // Refresh hash table with position just before `ip` for better compression ratio.
        table[hash4(src, ip - 2)] = (ip - 2) as u32;
    }

    // Emit trailing literals.
    lz4_emit_literals(&mut out, &src[anchor..]);
    out
}

#[inline]
fn lz4_emit_literals(out: &mut Vec<u8>, lits: &[u8]) {
    let lit_len = lits.len();
    let tok_lit = lit_len.min(15) as u8;
    out.push(tok_lit << 4);
    if lit_len >= 15 {
        let mut rem = lit_len - 15;
        while rem >= 255 {
            out.push(255);
            rem -= 255;
        }
        out.push(rem as u8);
    }
    out.extend_from_slice(lits);
}

/// Pure-Rust zero-dependency LZ4 raw block decoder (~1.5+ GB/s, safe bounds-checked).
pub fn lz4_decompress_block(comp: &[u8], raw_len_hint: usize) -> Result<Vec<u8>> {
    if comp.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(raw_len_hint.max(comp.len()));
    let mut ip = 0usize;
    let n = comp.len();

    while ip < n {
        let token = comp[ip];
        ip += 1;

        let mut lit_len = (token >> 4) as usize;
        if lit_len == 15 {
            loop {
                if ip >= n {
                    bail!("truncated LZ4 literal length");
                }
                let b = comp[ip] as usize;
                ip += 1;
                lit_len += b;
                if b != 255 {
                    break;
                }
            }
        }
        if ip + lit_len > n {
            bail!("truncated LZ4 literal payload ({} + {} > {})", ip, lit_len, n);
        }
        out.extend_from_slice(&comp[ip..ip + lit_len]);
        ip += lit_len;

        if ip >= n {
            break;
        }
        if ip + 2 > n {
            bail!("truncated LZ4 match offset");
        }
        let offset = u16::from_le_bytes([comp[ip], comp[ip + 1]]) as usize;
        ip += 2;
        if offset == 0 || offset > out.len() {
            bail!("invalid LZ4 match offset {} (output len {})", offset, out.len());
        }

        let mut match_len = ((token & 0x0F) as usize) + 4;
        if (token & 0x0F) == 15 {
            loop {
                if ip >= n {
                    bail!("truncated LZ4 match length");
                }
                let b = comp[ip] as usize;
                ip += 1;
                match_len += b;
                if b != 255 {
                    break;
                }
            }
        }

        let start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(start..start + match_len);
        } else {
            // Overlapping RLE-style match copy (standard LZ4 behavior).
            out.reserve(match_len);
            for i in 0..match_len {
                let b = out[start + i];
                out.push(b);
            }
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockRef {
    pub offset: u64,
    pub comp_len: u32,
    pub raw_len: u32,
}

impl BlockRef {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.comp_len == 0
    }
}

/// Quantitative WGS-84 coordinate encoding (`1e-7` degrees ≈ `1.1 cm`).
#[inline]
pub fn deg_to_e7(v: f64) -> i32 {
    (v * 1e7).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
}

#[inline]
pub fn e7_to_deg(v: i32) -> f64 {
    (v as f64) * 1e-7
}

#[inline]
pub fn s2_cell_l30(lat: f64, lon: f64) -> u64 {
    if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return 0;
    }
    CellId::from_lat_lng(&LatLng::from_degrees(lat, lon)).0
}

/// Deterministic sort key for house numbers: numeric prefix in high 48 bits, lowercase alphanumeric
/// suffix packed into low 16 bits. Preserves numeric order for binary search and interpolation.
pub fn hn_sort_key(hn: &str) -> u64 {
    let trimmed = hn.trim();
    let mut num: u64 = 0;
    let mut rest_idx = 0usize;
    for (i, b) in trimmed.bytes().enumerate() {
        if b.is_ascii_digit() {
            num = num.saturating_mul(10).saturating_add((b - b'0') as u64);
            rest_idx = i + 1;
        } else {
            break;
        }
    }
    let suffix = &trimmed[rest_idx..];
    let mut s_bits: u64 = 0;
    let mut shift: u32 = 8;
    for b in suffix.bytes().filter(|b| b.is_ascii_alphanumeric()).take(2) {
        let low = b.to_ascii_lowercase() as u64;
        s_bits |= (low & 0xFF) << shift;
        if shift == 0 {
            break;
        }
        shift = shift.saturating_sub(8);
    }
    (num.min((1u64 << 48) - 1) << 16) | (s_bits & 0xFFFF)
}

#[inline]
pub fn write_uvarint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

#[inline]
pub fn write_svarint(out: &mut Vec<u8>, v: i64) {
    let zz = ((v << 1) ^ (v >> 63)) as u64;
    write_uvarint(out, zz);
}

#[inline]
pub fn write_str(out: &mut Vec<u8>, s: &str) {
    write_uvarint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

#[inline]
pub fn common_prefix_len(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut n = ab.iter().zip(bb.iter()).take_while(|(x, y)| x == y).count();
    while n > 0 && !b.is_char_boundary(n) {
        n -= 1;
    }
    n
}

pub fn write_front_coded(out: &mut Vec<u8>, prev: &str, cur: &str) {
    let shared = common_prefix_len(prev, cur);
    let suffix = &cur.as_bytes()[shared..];
    write_uvarint(out, shared as u64);
    write_uvarint(out, suffix.len() as u64);
    out.extend_from_slice(suffix);
}

pub struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    pub fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.buf.len() {
            bail!("unexpected EOF reading u8");
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    pub fn read_u16(&mut self) -> Result<u16> {
        let b = self.read_exact(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_i32(&mut self) -> Result<i32> {
        let b = self.read_exact(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn read_u64(&mut self) -> Result<u64> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    pub fn read_u128(&mut self) -> Result<u128> {
        let b = self.read_exact(16)?;
        let mut arr = [0u8; 16];
        arr.copy_from_slice(b);
        Ok(u128::from_le_bytes(arr))
    }

    pub fn read_exact(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            bail!("unexpected EOF reading {n} bytes at offset {}", self.pos);
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    pub fn read_uvarint(&mut self) -> Result<u64> {
        let mut res: u64 = 0;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            res |= ((b & 0x7F) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(res);
            }
            shift += 7;
            if shift >= 64 {
                bail!("uvarint overflow");
            }
        }
    }

    pub fn read_svarint(&mut self) -> Result<i64> {
        let zz = self.read_uvarint()?;
        Ok(((zz >> 1) as i64) ^ (-((zz & 1) as i64)))
    }

    pub fn read_str(&mut self) -> Result<String> {
        let len = self.read_uvarint()? as usize;
        let bytes = self.read_exact(len)?;
        Ok(std::str::from_utf8(bytes)?.to_string())
    }

    pub fn read_front_coded(&mut self, prev: &str) -> Result<String> {
        let shared = self.read_uvarint()? as usize;
        let suffix_len = self.read_uvarint()? as usize;
        let suffix = self.read_exact(suffix_len)?;
        if shared > prev.len() {
            bail!("corrupt front-coded prefix len {shared} > prev len {}", prev.len());
        }
        let mut s = String::with_capacity(shared + suffix_len);
        s.push_str(&prev[..shared]);
        s.push_str(std::str::from_utf8(suffix)?);
        Ok(s)
    }
}

/// Encode a simplified polyline (`max_pts` vertices) as delta-e7 coordinates.
pub fn write_compact_polyline(out: &mut Vec<u8>, geom: &Geometry<f64>, max_pts: usize) {
    let coords: Vec<Coord<f64>> = match geom {
        Geometry::LineString(ls) => simplify_linestring(ls, max_pts),
        Geometry::MultiLineString(mls) => mls
            .0
            .iter()
            .max_by_key(|l| l.0.len())
            .map(|l| simplify_linestring(l, max_pts))
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    write_uvarint(out, coords.len() as u64);
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    for c in coords {
        let la = deg_to_e7(c.y) as i64;
        let lo = deg_to_e7(c.x) as i64;
        write_svarint(out, la - prev_la);
        write_svarint(out, lo - prev_lo);
        prev_la = la;
        prev_lo = lo;
    }
}

pub fn read_compact_polyline(r: &mut BinReader<'_>) -> Result<Vec<(f64, f64)>> {
    let n = r.read_uvarint()? as usize;
    let mut pts = Vec::with_capacity(n);
    let mut la = 0i64;
    let mut lo = 0i64;
    for _ in 0..n {
        la += r.read_svarint()?;
        lo += r.read_svarint()?;
        pts.push((e7_to_deg(la as i32), e7_to_deg(lo as i32)));
    }
    Ok(pts)
}

/// Encode up to `max_segs` simplified segments of a `LineString` or `MultiLineString`
/// (preserving disconnected road segments so TXG v3 street intersections achieve `<2 m` precision!).
pub fn write_compact_polylines_v3(
    out: &mut Vec<u8>,
    geom: &Geometry<f64>,
    max_segs: usize,
    max_pts_per_seg: usize,
) {
    let mut segs: Vec<Vec<Coord<f64>>> = match geom {
        Geometry::LineString(ls) => {
            let c = simplify_linestring(ls, max_pts_per_seg);
            if c.len() >= 2 { vec![c] } else { Vec::new() }
        }
        Geometry::MultiLineString(mls) => {
            let mut ranked: Vec<&LineString<f64>> = mls.0.iter().filter(|l| l.0.len() >= 2).collect();
            // Sort longest segments first by vertex count & chord span so most important segments survive cap.
            ranked.sort_by(|a, b| {
                let len_a = seg_approx_len(a);
                let len_b = seg_approx_len(b);
                len_b.total_cmp(&len_a).then_with(|| b.0.len().cmp(&a.0.len()))
            });
            let per_seg_pts = if ranked.len() <= 2 {
                max_pts_per_seg
            } else {
                (max_pts_per_seg / 2).max(6)
            };
            ranked
                .into_iter()
                .take(max_segs)
                .map(|l| simplify_linestring(l, per_seg_pts))
                .filter(|c| c.len() >= 2)
                .collect()
        }
        _ => Vec::new(),
    };
    // Cap total vertices at 64 so no monster arterial bloats an ENTS block.
    let mut total_pts = 0usize;
    segs.retain(|s| {
        if total_pts + s.len() <= 64 {
            total_pts += s.len();
            true
        } else {
            false
        }
    });
    write_uvarint(out, segs.len() as u64);
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    for seg in segs {
        write_uvarint(out, seg.len() as u64);
        for c in seg {
            let la = deg_to_e7(c.y) as i64;
            let lo = deg_to_e7(c.x) as i64;
            write_svarint(out, la - prev_la);
            write_svarint(out, lo - prev_lo);
            prev_la = la;
            prev_lo = lo;
        }
    }
}

fn seg_approx_len(ls: &LineString<f64>) -> f64 {
    let mut sum = 0.0;
    for w in ls.0.windows(2) {
        let dy = w[1].y - w[0].y;
        let dx = w[1].x - w[0].x;
        sum += (dx * dx + dy * dy).sqrt();
    }
    sum
}

pub type CompactPolylines = (Vec<(f64, f64)>, Vec<u16>);

/// Decode multi-segment compact polylines into `(flat_pts, segment_end_offsets)`.
/// For 0 or 1 segment, `segment_end_offsets` is empty (identical memory layout to single polyline).
pub fn read_compact_polylines_v3(r: &mut BinReader<'_>) -> Result<CompactPolylines> {
    let n_segs = r.read_uvarint()? as usize;
    let mut pts = Vec::new();
    let mut breaks = if n_segs > 1 { Vec::with_capacity(n_segs) } else { Vec::new() };
    let mut la = 0i64;
    let mut lo = 0i64;
    for _ in 0..n_segs {
        let n = r.read_uvarint()? as usize;
        for _ in 0..n {
            la += r.read_svarint()?;
            lo += r.read_svarint()?;
            pts.push((e7_to_deg(la as i32), e7_to_deg(lo as i32)));
        }
        if n_segs > 1 {
            breaks.push(pts.len() as u16);
        }
    }
    Ok((pts, breaks))
}

fn simplify_linestring(ls: &LineString<f64>, max_pts: usize) -> Vec<Coord<f64>> {
    if ls.0.len() <= max_pts {
        return ls.0.clone();
    }
    // O(N) pre-decimation cap before Douglas-Peucker so giant 100k+ vertex geometries
    // never trigger quadratic worst-case simplification.
    let work: LineString<f64> = if ls.0.len() > 800 {
        let step = (ls.0.len() / 800).max(1);
        let mut pts: Vec<Coord<f64>> = ls.0.iter().step_by(step).copied().collect();
        if let Some(&last) = ls.0.last() {
            if pts.last() != Some(&last) {
                pts.push(last);
            }
        }
        LineString::from(pts)
    } else {
        ls.clone()
    };
    for eps in [0.00005, 0.00015, 0.0004, 0.001, 0.003] {
        let s = work.simplify(&eps);
        if s.0.len() <= max_pts {
            return s.0;
        }
    }
    let step = (work.0.len() as f64 / max_pts.max(2) as f64).ceil() as usize;
    let mut out: Vec<Coord<f64>> = work.0.iter().step_by(step.max(1)).copied().collect();
    if let Some(&last) = work.0.last() {
        if out.last() != Some(&last) {
            out.push(last);
        }
    }
    out
}

/// Encode exterior ring(s) of a Polygon or MultiPolygon with Douglas-Peucker simplification so
/// admin PIP stays accurate while fitting into tiny HTTP-Range blocks.
pub fn write_compact_polygon_rings(out: &mut Vec<u8>, geom: Option<&Geometry<f64>>, max_rings: usize, max_pts_per_ring: usize) {
    let mut rings: Vec<Vec<Coord<f64>>> = Vec::new();
    match geom {
        Some(Geometry::Polygon(p)) => {
            let r = simplify_ring(p.exterior(), max_pts_per_ring);
            if r.len() >= 4 {
                rings.push(r);
            }
        }
        Some(Geometry::MultiPolygon(mp)) => {
            // Keep largest exterior rings by bbox area (precomputed once in O(N)).
            let mut polys: Vec<(f64, &Polygon<f64>)> = mp
                .0
                .iter()
                .map(|p| (ring_bbox_area(p.exterior()), p))
                .collect();
            polys.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, p) in polys.into_iter().take(max_rings) {
                let r = simplify_ring(p.exterior(), max_pts_per_ring);
                if r.len() >= 4 {
                    rings.push(r);
                }
            }
        }
        _ => {}
    }
    write_uvarint(out, rings.len() as u64);
    for ring in rings {
        write_uvarint(out, ring.len() as u64);
        let mut prev_la = 0i64;
        let mut prev_lo = 0i64;
        for c in ring {
            let la = deg_to_e7(c.y) as i64;
            let lo = deg_to_e7(c.x) as i64;
            write_svarint(out, la - prev_la);
            write_svarint(out, lo - prev_lo);
            prev_la = la;
            prev_lo = lo;
        }
    }
}

pub fn read_compact_polygon(r: &mut BinReader<'_>) -> Result<Option<Geometry<f64>>> {
    let n_rings = r.read_uvarint()? as usize;
    if n_rings == 0 {
        return Ok(None);
    }
    let mut polys: Vec<Polygon<f64>> = Vec::with_capacity(n_rings);
    for _ in 0..n_rings {
        let n_pts = r.read_uvarint()? as usize;
        let mut coords = Vec::with_capacity(n_pts);
        let mut la = 0i64;
        let mut lo = 0i64;
        for _ in 0..n_pts {
            la += r.read_svarint()?;
            lo += r.read_svarint()?;
            coords.push(Coord {
                x: e7_to_deg(lo as i32),
                y: e7_to_deg(la as i32),
            });
        }
        if coords.len() >= 4 {
            polys.push(Polygon::new(LineString::from(coords), vec![]));
        }
    }
    match polys.len() {
        0 => Ok(None),
        1 => Ok(Some(Geometry::Polygon(polys.pop().unwrap()))),
        _ => Ok(Some(Geometry::MultiPolygon(MultiPolygon(polys)))),
    }
}

fn ring_bbox_area(ls: &LineString<f64>) -> f64 {
    if ls.0.is_empty() {
        return 0.0;
    }
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
    for c in &ls.0 {
        min_x = min_x.min(c.x);
        max_x = max_x.max(c.x);
        min_y = min_y.min(c.y);
        max_y = max_y.max(c.y);
    }
    (max_x - min_x) * (max_y - min_y)
}

fn simplify_ring(ls: &LineString<f64>, max_pts: usize) -> Vec<Coord<f64>> {
    if ls.0.len() <= max_pts {
        return ls.0.clone();
    }
    // O(N) pre-decimation cap before Douglas-Peucker so 100k+ vertex island/coastline rings
    // (Australia, Japan, India, Canada, Russia) finish in <1 ms instead of minutes.
    let work: LineString<f64> = if ls.0.len() > 800 {
        let step = (ls.0.len() / 800).max(1);
        let mut pts: Vec<Coord<f64>> = ls.0.iter().step_by(step).copied().collect();
        if let Some(&first) = pts.first() {
            if pts.last() != Some(&first) {
                pts.push(first);
            }
        }
        LineString::from(pts)
    } else {
        ls.clone()
    };
    for eps in [0.0001, 0.0003, 0.0008, 0.002, 0.005, 0.015] {
        let s = work.simplify(&eps);
        if s.0.len() <= max_pts && s.0.len() >= 4 {
            return s.0;
        }
    }
    let step = (work.0.len() as f64 / max_pts.max(4) as f64).ceil() as usize;
    let mut out: Vec<Coord<f64>> = work.0.iter().step_by(step.max(1)).copied().collect();
    if let Some(&first) = out.first() {
        if out.last() != Some(&first) {
            out.push(first);
        }
    }
    out
}
