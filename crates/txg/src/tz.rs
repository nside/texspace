//! Serverless HTTP-Range IANA Timezone archive (`tz.txg`, magic `TXGZ`) and Sans-I/O
//! point-in-polygon + RFC 8536 TZif v2/v3 evaluator.
//!
//! Designed for Browsers, Cloudflare Workers, Deno, Bun, Node, and Rust CLI with zero backend
//! servers:
//! 1. One 64 KB probe loads the entire 444-zone + 1,356-polygon bounding-box directory (`~22 KB`).
//! 2. One parallel HTTP `206 Partial Content` round fetches only the 1–2 candidate polygon blocks
//!    and their tiny TZif rule blobs (`~10–35 KB` total, cached forever).
//! 3. Open-ocean points resolve in 0 extra RTTs to nautical `Etc/GMT±N`.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Result, bail};
use geo::{BoundingRect, Contains, Coord, LineString, Point, Polygon};
use serde::{Deserialize, Serialize};

use crate::codec::*;
use crate::query::{RangeReq, RangeStats, Step, TxgCache};

pub const MAGIC_TZ: [u8; 8] = *b"TXGZ\x01\x00\x00\x00";
pub const TZ_HEADER_SIZE: usize = 32;
pub const TZ_INITIAL_PROBE_BYTES: u32 = 65_536;

/// Input zone record for [`write_tz_txg`].
#[derive(Clone, Debug)]
pub struct TzZoneInput {
    pub tzid: String,
    pub tzif: Vec<u8>,
}

/// Input polygon record for [`write_tz_txg`].
#[derive(Clone, Debug)]
pub struct TzPolyInput {
    pub zone_idx: u16,
    pub polygon: Polygon<f64>,
}

#[derive(Clone, Debug)]
pub struct TzWriteStats {
    pub zones: usize,
    pub polys: usize,
    pub root_bytes: u32,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct TzZoneMeta {
    pub tzid: String,
    pub tzif_block: BlockRef,
}

#[derive(Clone, Debug)]
pub(crate) struct TzPolyMeta {
    pub zone_idx: u16,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub(crate) struct TzRoot {
    pub compression: Compression,
    pub zones: Vec<TzZoneMeta>,
    pub polys: Vec<TzPolyMeta>,
}

/// Result of a serverless `tz.txg` timezone lookup.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgTimezoneResponse {
    pub tzid: String,
    pub abbreviation: String,
    pub utc_offset_secs: i32,
    pub raw_offset_secs: i32,
    pub dst_offset_secs: i32,
    pub utc_offset: String,
    pub is_dst: bool,
    pub local_time: String,
    pub timestamp: i64,
    pub lat: f64,
    pub lon: f64,
    pub range_stats: RangeStats,
}

/// Build a static `tz.txg` archive from IANA zone TZif blobs and polygons.
pub fn write_tz_txg(
    out_path: &Path,
    zones: &[TzZoneInput],
    polys: &[TzPolyInput],
) -> Result<TzWriteStats> {
    let compression = Compression::Deflate;

    // 1. Pre-encode all TZif and Polygon blocks so we know exact byte offsets after the root.
    let mut zone_blocks: Vec<Vec<u8>> = Vec::with_capacity(zones.len());
    let mut zone_raw_lens: Vec<u32> = Vec::with_capacity(zones.len());
    for z in zones {
        let comp = if z.tzif.is_empty() {
            Vec::new()
        } else {
            compress_block(&z.tzif, compression)?
        };
        zone_raw_lens.push(z.tzif.len() as u32);
        zone_blocks.push(comp);
    }

    // Sort polygons ascending by bbox area so tiny enclaves (e.g. America/Phoenix, Europe/Vatican)
    // match before surrounding broader zones.
    struct EncPoly {
        zone_idx: u16,
        min_lat_e7: i32,
        min_lon_e7: i32,
        max_lat_e7: i32,
        max_lon_e7: i32,
        area: f64,
        raw_len: u32,
        comp: Vec<u8>,
    }
    let mut enc_polys: Vec<EncPoly> = Vec::with_capacity(polys.len());
    for p in polys {
        let Some(rect) = p.polygon.bounding_rect() else {
            continue;
        };
        let raw = encode_tz_polygon(&p.polygon);
        let comp = compress_block(&raw, compression)?;
        let area = ((rect.max().y - rect.min().y).max(1e-6))
            * ((rect.max().x - rect.min().x).max(1e-6));
        enc_polys.push(EncPoly {
            zone_idx: p.zone_idx,
            min_lat_e7: deg_to_e7(rect.min().y),
            min_lon_e7: deg_to_e7(rect.min().x),
            max_lat_e7: deg_to_e7(rect.max().y),
            max_lon_e7: deg_to_e7(rect.max().x),
            area,
            raw_len: raw.len() as u32,
            comp,
        });
    }
    enc_polys.sort_by(|a, b| a.area.total_cmp(&b.area));

    // Layout: [Header (32B)] [Root Block] [optional zero pad] [TZif Blocks] [Polygon Blocks].
    // Two-pass encoding: pass 1 computes compressed root size, then reserves `root_cap = len + 128`
    // so pass 2 writes exact offsets with `root_comp.len() <= root_cap` (never mutating the deflate stream!).
    let encode_root = |start_offset: u64| -> Result<(Vec<u8>, u32)> {
        let mut cursor = start_offset;
        let mut raw = Vec::with_capacity(zones.len() * 32 + enc_polys.len() * 28);
        write_uvarint(&mut raw, zones.len() as u64);
        for (i, z) in zones.iter().enumerate() {
            write_str(&mut raw, &z.tzid);
            let clen = zone_blocks[i].len() as u32;
            write_uvarint(&mut raw, if clen == 0 { 0 } else { cursor });
            write_uvarint(&mut raw, clen as u64);
            write_uvarint(&mut raw, zone_raw_lens[i] as u64);
            cursor += clen as u64;
        }
        write_uvarint(&mut raw, enc_polys.len() as u64);
        for ep in &enc_polys {
            write_uvarint(&mut raw, ep.zone_idx as u64);
            raw.extend_from_slice(&ep.min_lat_e7.to_le_bytes());
            raw.extend_from_slice(&ep.min_lon_e7.to_le_bytes());
            raw.extend_from_slice(&ep.max_lat_e7.to_le_bytes());
            raw.extend_from_slice(&ep.max_lon_e7.to_le_bytes());
            let clen = ep.comp.len() as u32;
            write_uvarint(&mut raw, cursor);
            write_uvarint(&mut raw, clen as u64);
            write_uvarint(&mut raw, ep.raw_len as u64);
            cursor += clen as u64;
        }
        let raw_len = raw.len() as u32;
        let comp = compress_block(&raw, compression)?;
        Ok((comp, raw_len))
    };

    let (probe_comp, _) = encode_root((TZ_HEADER_SIZE as u64) + 65_536)?;
    let reserved_root = probe_comp.len() + 256;
    let data_start = (TZ_HEADER_SIZE + reserved_root) as u64;
    let (root_comp, root_raw_len) = encode_root(data_start)?;
    if root_comp.len() > reserved_root {
        bail!(
            "tz.txg root grew past reservation ({} > {reserved_root})",
            root_comp.len()
        );
    }
    let pad_len = reserved_root - root_comp.len();

    let file = File::create(out_path)?;
    let mut w = BufWriter::new(file);

    // Header (32 bytes)
    let mut hdr = [0u8; TZ_HEADER_SIZE];
    hdr[0..8].copy_from_slice(&MAGIC_TZ);
    hdr[8] = compression as u8;
    hdr[12..20].copy_from_slice(&(TZ_HEADER_SIZE as u64).to_le_bytes());
    hdr[20..24].copy_from_slice(&(root_comp.len() as u32).to_le_bytes());
    hdr[24..28].copy_from_slice(&root_raw_len.to_le_bytes());
    hdr[28..32].copy_from_slice(&(zones.len() as u32).to_le_bytes());
    w.write_all(&hdr)?;
    w.write_all(&root_comp)?;
    if pad_len > 0 {
        w.write_all(&vec![0u8; pad_len])?;
    }

    let mut total_bytes = data_start;
    for zb in &zone_blocks {
        w.write_all(zb)?;
        total_bytes += zb.len() as u64;
    }
    for ep in &enc_polys {
        w.write_all(&ep.comp)?;
        total_bytes += ep.comp.len() as u64;
    }
    w.flush()?;

    Ok(TzWriteStats {
        zones: zones.len(),
        polys: enc_polys.len(),
        root_bytes: root_comp.len() as u32,
        total_bytes,
    })
}

fn encode_tz_polygon(poly: &Polygon<f64>) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    let n_rings = 1 + poly.interiors().len();
    write_uvarint(&mut out, n_rings as u64);
    write_ring(&mut out, poly.exterior());
    for hole in poly.interiors() {
        write_ring(&mut out, hole);
    }
    out
}

fn write_ring(out: &mut Vec<u8>, ring: &LineString<f64>) {
    write_uvarint(out, ring.0.len() as u64);
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    for c in &ring.0 {
        let la = deg_to_e7(c.y) as i64;
        let lo = deg_to_e7(c.x) as i64;
        write_svarint(out, la - prev_la);
        write_svarint(out, lo - prev_lo);
        prev_la = la;
        prev_lo = lo;
    }
}

pub(crate) fn decode_tz_polygon(raw: &[u8]) -> Result<Polygon<f64>> {
    let mut r = BinReader::new(raw);
    let n_rings = r.read_uvarint()? as usize;
    if n_rings == 0 {
        bail!("empty timezone polygon");
    }
    let read_ring = |r: &mut BinReader<'_>| -> Result<LineString<f64>> {
        let n_pts = r.read_uvarint()? as usize;
        let mut pts = Vec::with_capacity(n_pts);
        let mut la = 0i64;
        let mut lo = 0i64;
        for _ in 0..n_pts {
            la += r.read_svarint()?;
            lo += r.read_svarint()?;
            pts.push(Coord {
                x: e7_to_deg(lo as i32),
                y: e7_to_deg(la as i32),
            });
        }
        Ok(LineString::from(pts))
    };
    let ext = read_ring(&mut r)?;
    let mut ints = Vec::with_capacity(n_rings.saturating_sub(1));
    for _ in 1..n_rings {
        ints.push(read_ring(&mut r)?);
    }
    Ok(Polygon::new(ext, ints))
}

pub(crate) fn decode_tz_header(buf: &[u8]) -> Result<(Compression, BlockRef)> {
    if buf.len() < TZ_HEADER_SIZE || buf[0..8] != MAGIC_TZ {
        bail!("invalid tz.txg header magic");
    }
    let compression = Compression::from_u8(buf[8])?;
    let root_off = u64::from_le_bytes(buf[12..20].try_into()?);
    let root_comp = u32::from_le_bytes(buf[20..24].try_into()?);
    let root_raw = u32::from_le_bytes(buf[24..28].try_into()?);
    Ok((
        compression,
        BlockRef {
            offset: root_off,
            comp_len: root_comp,
            raw_len: root_raw,
        },
    ))
}

pub(crate) fn decode_tz_root(compression: Compression, comp_root: &[u8], raw_len: u32) -> Result<TzRoot> {
    let raw = decompress_block(comp_root, compression, raw_len as usize)?;
    let mut r = BinReader::new(&raw);
    let n_zones = r.read_uvarint()? as usize;
    let mut zones = Vec::with_capacity(n_zones);
    for _ in 0..n_zones {
        let tzid = r.read_str()?;
        let offset = r.read_uvarint()?;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        zones.push(TzZoneMeta {
            tzid,
            tzif_block: BlockRef {
                offset,
                comp_len,
                raw_len,
            },
        });
    }
    let n_polys = r.read_uvarint()? as usize;
    let mut polys = Vec::with_capacity(n_polys);
    for _ in 0..n_polys {
        let zone_idx = r.read_uvarint()? as u16;
        let min_lat = e7_to_deg(i32::from_le_bytes(r.read_exact(4)?.try_into()?));
        let min_lon = e7_to_deg(i32::from_le_bytes(r.read_exact(4)?.try_into()?));
        let max_lat = e7_to_deg(i32::from_le_bytes(r.read_exact(4)?.try_into()?));
        let max_lon = e7_to_deg(i32::from_le_bytes(r.read_exact(4)?.try_into()?));
        let offset = r.read_uvarint()?;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        polys.push(TzPolyMeta {
            zone_idx,
            min_lat,
            min_lon,
            max_lat,
            max_lon,
            block: BlockRef {
                offset,
                comp_len,
                raw_len,
            },
        });
    }
    Ok(TzRoot {
        compression,
        zones,
        polys,
    })
}

/// Sans-I/O serverless IANA timezone lookup against a static `tz.txg` archive.
pub fn step_timezone(
    tz_path: &str,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    unix_ts: i64,
) -> Result<Step<TxgTimezoneResponse>> {
    if !lat.is_finite() || !lon.is_finite() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        bail!("invalid WGS84 coordinate ({lat}, {lon})");
    }

    let mut missing: Vec<RangeReq> = Vec::new();
    let Some(root) = cache.ensure_tz_root(tz_path, &mut missing)? else {
        return Ok(Step::NeedRanges(missing));
    };

    // Candidate polygons whose bbox contains `(lat, lon)` (already sorted ascending by area!).
    let cands: Vec<(usize, u16, BlockRef)> = root
        .polys
        .iter()
        .enumerate()
        .filter(|(_, p)| lat >= p.min_lat && lat <= p.max_lat && lon >= p.min_lon && lon <= p.max_lon)
        .map(|(idx, p)| (idx, p.zone_idx, p.block))
        .collect();

    // Fetch all candidate polygon blocks + their zones' TZif blobs in 1 parallel RTT!
    let mut loaded_polys: Vec<(u16, std::sync::Arc<Polygon<f64>>)> = Vec::with_capacity(cands.len());
    for (_, zone_idx, blk) in &cands {
        if let Some(poly) = cache.get_tz_poly(tz_path, root.compression, *blk, &mut missing)? {
            loaded_polys.push((*zone_idx, poly));
        }
        if let Some(zm) = root.zones.get(*zone_idx as usize) {
            if !zm.tzif_block.is_empty() {
                let _ = cache.get_tz_tzif(tz_path, root.compression, zm.tzif_block, &mut missing)?;
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let pt = Point::new(lon, lat);
    let mut matched_zone_idx: Option<u16> = None;
    for (zone_idx, poly) in &loaded_polys {
        if poly.contains(&pt) {
            matched_zone_idx = Some(*zone_idx);
            break;
        }
    }

    let (tzid, tzif_bytes): (String, std::sync::Arc<Vec<u8>>) = if let Some(zi) = matched_zone_idx {
        let zm = &root.zones[zi as usize];
        let tzif = if zm.tzif_block.is_empty() {
            std::sync::Arc::new(Vec::new())
        } else {
            cache
                .get_tz_tzif(tz_path, root.compression, zm.tzif_block, &mut missing)?
                .unwrap_or_else(|| std::sync::Arc::new(Vec::new()))
        };
        (zm.tzid.clone(), tzif)
    } else {
        (nautical_tzid(lon), std::sync::Arc::new(Vec::new()))
    };

    let ev = evaluate_zone(&tzid, &tzif_bytes, unix_ts);
    let utc_offset = format_utc_offset(ev.utc_offset_secs);
    let local_time = format_rfc3339_local(unix_ts, ev.utc_offset_secs);

    Ok(Step::Done(TxgTimezoneResponse {
        tzid,
        abbreviation: ev.abbreviation,
        utc_offset_secs: ev.utc_offset_secs,
        raw_offset_secs: ev.raw_offset_secs,
        dst_offset_secs: ev.dst_offset_secs,
        utc_offset,
        is_dst: ev.is_dst,
        local_time,
        timestamp: unix_ts,
        lat,
        lon,
        range_stats: cache.take_query_stats(),
    }))
}

// ---------------------------------------------------------------------------
// Pure-Rust RFC 8536 TZif v2/v3 + POSIX Footer Evaluator (WASM-native)
// ---------------------------------------------------------------------------

fn nautical_tzid(lon: f64) -> String {
    let h = (lon / 15.0).round().clamp(-12.0, 12.0) as i32;
    if h == 0 {
        "Etc/UTC".to_string()
    } else if h > 0 {
        format!("Etc/GMT-{h}")
    } else {
        format!("Etc/GMT+{}", -h)
    }
}

#[derive(Clone, Debug)]
struct TzEval {
    abbreviation: String,
    utc_offset_secs: i32,
    raw_offset_secs: i32,
    dst_offset_secs: i32,
    is_dst: bool,
}

fn evaluate_zone(tzid: &str, tzif: &[u8], unix_ts: i64) -> TzEval {
    if !tzif.is_empty() {
        if let Some(ev) = eval_tzif(tzif, unix_ts) {
            return ev;
        }
    }
    if tzid.eq_ignore_ascii_case("Etc/UTC") || tzid.eq_ignore_ascii_case("UTC") {
        return TzEval {
            abbreviation: "UTC".to_string(),
            utc_offset_secs: 0,
            raw_offset_secs: 0,
            dst_offset_secs: 0,
            is_dst: false,
        };
    }
    if let Some(rest) = tzid.strip_prefix("Etc/GMT") {
        if let Ok(sign_h) = rest.parse::<i32>() {
            let off = -sign_h * 3600;
            return TzEval {
                abbreviation: format_short_utc_abbr(off),
                utc_offset_secs: off,
                raw_offset_secs: off,
                dst_offset_secs: 0,
                is_dst: false,
            };
        }
    }
    TzEval {
        abbreviation: "UTC".to_string(),
        utc_offset_secs: 0,
        raw_offset_secs: 0,
        dst_offset_secs: 0,
        is_dst: false,
    }
}

fn format_short_utc_abbr(offset_secs: i32) -> String {
    if offset_secs == 0 {
        return "UTC".to_string();
    }
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs = offset_secs.unsigned_abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    if m == 0 {
        format!("{sign}{h:02}")
    } else {
        format!("{sign}{h:02}{m:02}")
    }
}

fn eval_tzif(data: &[u8], unix_ts: i64) -> Option<TzEval> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let ver = data[4];
    let read_u32 = |off: usize| -> Option<usize> {
        let s = data.get(off..off + 4)?;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize)
    };
    let read_i32 = |off: usize| -> Option<i32> {
        let s = data.get(off..off + 4)?;
        Some(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };
    let read_i64 = |off: usize| -> Option<i64> {
        let s = data.get(off..off + 8)?;
        Some(i64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
    };

    let v1_isut = read_u32(20)?;
    let v1_isstd = read_u32(24)?;
    let v1_leap = read_u32(28)?;
    let v1_time = read_u32(32)?;
    let v1_type = read_u32(36)?;
    let v1_char = read_u32(40)?;

    let (hdr_off, is_64bit) = if matches!(ver, b'2' | b'3' | b'4') {
        let v1_body = v1_time * 4 + v1_time + v1_type * 6 + v1_char + v1_leap * 8 + v1_isstd + v1_isut;
        let off = 44 + v1_body;
        if data.get(off..off + 4) == Some(b"TZif") {
            (off, true)
        } else {
            (0, false)
        }
    } else {
        (0, false)
    };

    let isut = read_u32(hdr_off + 20)?;
    let isstd = read_u32(hdr_off + 24)?;
    let leap = read_u32(hdr_off + 28)?;
    let timecnt = read_u32(hdr_off + 32)?;
    let typecnt = read_u32(hdr_off + 36)?;
    let charcnt = read_u32(hdr_off + 40)?;
    if typecnt == 0 {
        return None;
    }

    let ts_size = if is_64bit { 8 } else { 4 };
    let times_off = hdr_off + 44;
    let types_off = times_off + timecnt * ts_size;
    let ttinfo_off = types_off + timecnt;
    let chars_off = ttinfo_off + typecnt * 6;
    let leap_off = chars_off + charcnt;
    let footer_off = leap_off + leap * (ts_size + 4) + isstd + isut;
    if chars_off + charcnt > data.len() {
        return None;
    }

    let mut ttinfos = Vec::with_capacity(typecnt);
    for i in 0..typecnt {
        let base = ttinfo_off + i * 6;
        ttinfos.push((read_i32(base)?, data[base + 4] != 0, data[base + 5] as usize));
    }

    let read_abbr = |desig: usize| -> String {
        let slice = &data[chars_off..chars_off + charcnt];
        if desig >= slice.len() {
            return String::new();
        }
        let end = slice[desig..].iter().position(|&b| b == 0).map(|p| desig + p).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[desig..end]).to_string()
    };

    let get_trans = |i: usize| -> i64 {
        let pos = times_off + i * ts_size;
        if is_64bit { read_i64(pos).unwrap_or(0) } else { read_i32(pos).unwrap_or(0) as i64 }
    };

    if is_64bit && footer_off < data.len() {
        let past_last = timecnt == 0 || unix_ts >= get_trans(timecnt - 1);
        if past_last {
            if let Ok(footer_raw) = std::str::from_utf8(&data[footer_off..]) {
                let footer = footer_raw.trim();
                if !footer.is_empty() {
                    if let Some(ev) = eval_posix_tz(footer, unix_ts) {
                        return Some(ev);
                    }
                }
            }
        }
    }

    let chosen_idx = if timecnt == 0 {
        0usize
    } else if unix_ts < get_trans(0) {
        ttinfos.iter().position(|t| !t.1).unwrap_or(0)
    } else {
        let mut lo = 0usize;
        let mut hi = timecnt;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if get_trans(mid) <= unix_ts { lo = mid; } else { hi = mid; }
        }
        let idx = data[types_off + lo] as usize;
        if idx < typecnt { idx } else { 0 }
    };

    let (utc_offset_secs, is_dst, desig) = ttinfos[chosen_idx];
    let raw_offset_secs = if !is_dst {
        utc_offset_secs
    } else {
        let mut std_off = utc_offset_secs - 3600;
        if timecnt > 0 {
            for k in (0..timecnt).rev() {
                let idx = data[types_off + k] as usize;
                if idx < typecnt && !ttinfos[idx].1 && get_trans(k) <= unix_ts + 31_622_400 {
                    std_off = ttinfos[idx].0;
                    break;
                }
            }
        } else if let Some(t) = ttinfos.iter().find(|t| !t.1) {
            std_off = t.0;
        }
        std_off
    };
    let dst_offset_secs = if is_dst { utc_offset_secs - raw_offset_secs } else { 0 };
    let mut abbreviation = read_abbr(desig);
    if abbreviation.is_empty() {
        abbreviation = format_short_utc_abbr(utc_offset_secs);
    }

    Some(TzEval {
        abbreviation,
        utc_offset_secs,
        raw_offset_secs,
        dst_offset_secs,
        is_dst,
    })
}

fn eval_posix_tz(spec: &str, unix_ts: i64) -> Option<TzEval> {
    let mut parts = spec.split(',');
    let tz_part = parts.next()?.trim();
    let start_rule = parts.next();
    let end_rule = parts.next();

    let (std_abbr, rest) = parse_posix_abbr(tz_part)?;
    let (std_off_posix, rest) = parse_posix_offset(rest)?;
    let raw_offset_secs = -std_off_posix;
    if rest.is_empty() || start_rule.is_none() || end_rule.is_none() {
        return Some(TzEval {
            abbreviation: std_abbr,
            utc_offset_secs: raw_offset_secs,
            raw_offset_secs,
            dst_offset_secs: 0,
            is_dst: false,
        });
    }
    let (dst_abbr, rest2) = parse_posix_abbr(rest)?;
    let dst_offset_total = if rest2.is_empty() {
        raw_offset_secs + 3600
    } else {
        -parse_posix_offset(rest2)?.0
    };
    let (year, _, _, _, _, _) = civil_from_unix(unix_ts + raw_offset_secs as i64);
    let start_utc = eval_posix_rule_secs(year, start_rule?)? - raw_offset_secs as i64;
    let end_utc = eval_posix_rule_secs(year, end_rule?)? - dst_offset_total as i64;
    let is_dst = if start_utc < end_utc {
        unix_ts >= start_utc && unix_ts < end_utc
    } else {
        unix_ts >= start_utc || unix_ts < end_utc
    };
    if is_dst {
        Some(TzEval {
            abbreviation: dst_abbr,
            utc_offset_secs: dst_offset_total,
            raw_offset_secs,
            dst_offset_secs: dst_offset_total - raw_offset_secs,
            is_dst: true,
        })
    } else {
        Some(TzEval {
            abbreviation: std_abbr,
            utc_offset_secs: raw_offset_secs,
            raw_offset_secs,
            dst_offset_secs: 0,
            is_dst: false,
        })
    }
}

fn parse_posix_abbr(s: &str) -> Option<(String, &str)> {
    if let Some(rest) = s.strip_prefix('<') {
        let end = rest.find('>')?;
        Some((rest[..end].to_string(), &rest[end + 1..]))
    } else {
        let end = s.find(|c: char| c.is_ascii_digit() || c == '+' || c == '-').unwrap_or(s.len());
        (end > 0).then(|| (s[..end].to_string(), &s[end..]))
    }
}

fn parse_posix_offset(s: &str) -> Option<(i32, &str)> {
    let b = s.as_bytes();
    let mut i = 0;
    let sign = if i < b.len() && b[i] == b'-' { i += 1; -1 } else if i < b.len() && b[i] == b'+' { i += 1; 1 } else { 1 };
    let hs = i;
    while i < b.len() && b[i].is_ascii_digit() { i += 1; }
    if i == hs { return None; }
    let h: i32 = s[hs..i].parse().ok()?;
    let (mut m, mut sec) = (0i32, 0i32);
    if i < b.len() && b[i] == b':' {
        i += 1;
        let ms = i;
        while i < b.len() && b[i].is_ascii_digit() { i += 1; }
        m = s[ms..i].parse().ok()?;
        if i < b.len() && b[i] == b':' {
            i += 1;
            let ss = i;
            while i < b.len() && b[i].is_ascii_digit() { i += 1; }
            sec = s[ss..i].parse().ok()?;
        }
    }
    Some((sign * (h * 3600 + m * 60 + sec), &s[i..]))
}

fn eval_posix_rule_secs(year: i32, rule: &str) -> Option<i64> {
    let (date_part, time_part) = match rule.split_once('/') {
        Some((d, t)) => (d.trim(), Some(t.trim())),
        None => (rule.trim(), None),
    };
    let time_secs: i64 = match time_part {
        Some(t) => parse_posix_offset(t)?.0 as i64,
        None => 2 * 3600,
    };
    let rest = date_part.strip_prefix('M')?;
    let mut it = rest.split('.');
    let month: u32 = it.next()?.parse().ok()?;
    let week: u32 = it.next()?.parse().ok()?;
    let dow: u32 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=5).contains(&week) || dow > 6 {
        return None;
    }
    let days_in_m = days_in_month(year, month);
    let first_dow = ((days_from_civil(year, month, 1) + 4).rem_euclid(7)) as u32;
    let first_target = 1 + ((dow + 7 - first_dow) % 7);
    let mut day = first_target + (week - 1) * 7;
    while day > days_in_m { day -= 7; }
    Some(days_from_civil(year, month, day) * 86_400 + time_secs)
}

fn is_leap_year(y: i32) -> bool { (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) }
fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap_year(y) { 29 } else { 28 },
        _ => 30,
    }
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64 - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let (m, d) = (m as u64, d as u64);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn civil_from_unix(unix_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let sod = unix_secs.rem_euclid(86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m, d, sod / 3600, (sod % 3600) / 60, sod % 60)
}

fn format_utc_offset(offset_secs: i32) -> String {
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs = offset_secs.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

fn format_rfc3339_local(unix_ts: i64, offset_secs: i32) -> String {
    let (y, m, d, hh, mm, ss) = civil_from_unix(unix_ts + offset_secs as i64);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{}", format_utc_offset(offset_secs))
}
