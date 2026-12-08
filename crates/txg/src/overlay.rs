//! Serverless Private Overlays (`TXGO` static HTTP-Range format + in-memory `MountedOverlay`).
//!
//! Enables mounting private business datasets (stores, warehouses, EV chargers, fiber hubs,
//! custom POIs) on top of the public TXG planet archive with zero backend servers:
//!
//! 1. **Static HTTP-Range `TXGO` archive (`pack-overlay`)**: packs CSV / TSV / GeoJSON sites into a
//!    single static `.txg` file sorted by S2 L30 Hilbert cell with a compressed alphabetical term index.
//!    Host on S3/R2/CDN and pass `overlays: ["https://cdn.example.com/stores.txg"]`.
//! 2. **In-memory browser / runtime mount (`mountOverlay` / `mountGeoJSON`)**: mounts JSON or GeoJSON
//!    directly into `TxgCache` RAM with 0 CLI steps and 0 network RTTs.
//!
//! Both overlay kinds fuse automatically into `step_search`, `step_autocomplete`, `step_reverse`,
//! and `step_nearby`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use s2rst::s2::CellId;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use texspace_spatial::{cover_point, haversine_meters};
use texspace_text::{compute_highlights, normalize_attribute, tokenize};

use crate::codec::*;
use crate::format::{StrFence, find_str_fence, find_str_prefix_fences};
use crate::query::fuzzy::{
    damerau_levenshtein_bounded, fuzzy_find_in_sorted_rows_weighted, is_fuzzy_eligible,
};
use crate::query::{
    RangeReq, TxgCache, TxgHit, TxgQueryOptions, TxgReverseHit,
};

pub const MAGIC_OVERLAY: [u8; 8] = *b"TXGO\x01\x00\x00\x00";
pub const OVERLAY_HEADER_SIZE: usize = 32;
/// Matches `LAYER_INITIAL_PROBE_BYTES` (64 KiB) so small overlays resolve in 1 single HTTP 206 RTT.
pub const OVERLAY_INITIAL_PROBE_BYTES: u32 = 65_536;

/// Input site record for [`write_overlay_txg`] and [`TxgCache::mount_overlay`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlaySiteInput {
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub address: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default)]
    pub properties: JsonValue,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayWriteStats {
    pub overlay_name: String,
    pub sites: usize,
    pub terms: usize,
    pub site_blocks: usize,
    pub term_blocks: usize,
    pub root_bytes: u32,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct OverlaySite {
    pub site_idx: u32,
    pub s2_cell: u64,
    pub id: String,
    pub name: String,
    pub category: String,
    pub address: String,
    pub lat: f64,
    pub lon: f64,
    pub properties: JsonValue,
}

#[derive(Clone, Debug)]
pub(crate) struct OverlaySiteFence {
    pub first_site_idx: u32,
    pub last_site_idx: u32,
    pub first_s2: u64,
    pub last_s2: u64,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub(crate) struct OverlayTermRow {
    pub term: String,
    pub site_indices: Vec<u32>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct OverlayRoot {
    pub compression: Compression,
    pub name: String,
    pub description: String,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub site_count: u32,
    pub site_fences: Vec<OverlaySiteFence>,
    pub term_fences: Vec<StrFence>,
}

impl OverlayRoot {
    pub(crate) fn find_site_block_by_idx(&self, site_idx: u32) -> Option<OverlaySiteFence> {
        let i = self.site_fences.partition_point(|f| f.last_site_idx < site_idx);
        let f = self.site_fences.get(i)?;
        (site_idx >= f.first_site_idx && site_idx <= f.last_site_idx).then(|| f.clone())
    }

    pub(crate) fn find_site_blocks_for_s2_range(
        &self,
        rmin: u64,
        rmax: u64,
        max_blocks: usize,
    ) -> Vec<OverlaySiteFence> {
        let mut out = Vec::new();
        let start = self.site_fences.partition_point(|f| f.last_s2 < rmin);
        for f in &self.site_fences[start..] {
            if f.first_s2 > rmax {
                break;
            }
            out.push(f.clone());
            if out.len() >= max_blocks {
                break;
            }
        }
        out
    }
}

/// In-memory mounted overlay index (zero CLI, zero network RTTs).
#[derive(Clone, Debug)]
pub(crate) struct MountedOverlay {
    pub name: String,
    pub sites: Vec<OverlaySite>,
    pub terms: BTreeMap<String, Vec<u32>>,
}

impl MountedOverlay {
    pub(crate) fn from_inputs(name: impl Into<String>, inputs: Vec<OverlaySiteInput>) -> Self {
        let name = name.into();
        let mut sites: Vec<OverlaySite> = inputs
            .into_iter()
            .filter(|s| s.lat.is_finite() && s.lon.is_finite() && !s.name.trim().is_empty())
            .map(|s| OverlaySite {
                site_idx: 0,
                s2_cell: s2_cell_l30(s.lat, s.lon),
                id: s.id,
                name: s.name.trim().to_string(),
                category: s.category.trim().to_string(),
                address: s.address.trim().to_string(),
                lat: s.lat,
                lon: s.lon,
                properties: normalize_props(s.properties),
            })
            .collect();
        sites.sort_by_key(|s| s.s2_cell);
        for (i, s) in sites.iter_mut().enumerate() {
            s.site_idx = i as u32;
            if s.id.is_empty() {
                s.id = format!("site_{i}");
            }
        }
        let terms = build_overlay_term_map(&sites);
        Self { name, sites, terms }
    }

    pub(crate) fn sites_in_s2_range(&self, rmin: u64, rmax: u64) -> &[OverlaySite] {
        let lo = self.sites.partition_point(|s| s.s2_cell < rmin);
        let hi = self.sites.partition_point(|s| s.s2_cell <= rmax);
        &self.sites[lo..hi]
    }
}

fn normalize_props(v: JsonValue) -> JsonValue {
    match v {
        JsonValue::Null => JsonValue::Object(serde_json::Map::new()),
        other => other,
    }
}

fn extract_site_index_terms(site: &OverlaySite) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        let t = s.trim();
        if t.len() >= 2 && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    };

    let name_norm = normalize_attribute(&site.name);
    push(name_norm.clone());
    for tok in tokenize(&site.name) {
        if tok.len() >= 2 {
            push(tok);
        }
    }
    if !site.category.is_empty() {
        let cat_norm = normalize_attribute(&site.category);
        push(cat_norm);
        for tok in tokenize(&site.category) {
            if tok.len() >= 2 {
                push(tok);
            }
        }
    }
    if !site.address.is_empty() {
        let addr_norm = normalize_attribute(&site.address);
        push(addr_norm);
        for tok in tokenize(&site.address) {
            if tok.len() >= 2 {
                push(tok);
            }
        }
    }
    if !site.id.is_empty() {
        let id_norm = site.id.trim().to_ascii_lowercase();
        if id_norm.len() >= 2 {
            push(id_norm);
        }
    }
    out
}

fn build_overlay_term_map(sites: &[OverlaySite]) -> BTreeMap<String, Vec<u32>> {
    let mut map: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for s in sites {
        for term in extract_site_index_terms(s) {
            let list = map.entry(term).or_default();
            if list.last().copied() != Some(s.site_idx) {
                list.push(s.site_idx);
            }
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Binary TXGO Codec
// ---------------------------------------------------------------------------

fn encode_site_block(sites: &[OverlaySite]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(sites.len() * 96);
    write_uvarint(&mut out, sites.len() as u64);
    let mut prev_idx = 0u32;
    for s in sites {
        write_uvarint(&mut out, (s.site_idx - prev_idx) as u64);
        prev_idx = s.site_idx;
        out.extend_from_slice(&s.s2_cell.to_le_bytes());
        out.extend_from_slice(&deg_to_e7(s.lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(s.lon).to_le_bytes());
        write_str(&mut out, &s.id);
        write_str(&mut out, &s.name);
        write_str(&mut out, &s.category);
        write_str(&mut out, &s.address);
        let pjson = if s.properties.as_object().is_some_and(|m| m.is_empty()) {
            String::new()
        } else {
            serde_json::to_string(&s.properties)?
        };
        write_str(&mut out, &pjson);
    }
    Ok(out)
}

pub(crate) fn decode_overlay_site_block(
    comp: &[u8],
    codec: Compression,
    raw_len_hint: usize,
) -> Result<Vec<OverlaySite>> {
    let raw = decompress_block(comp, codec, raw_len_hint)?;
    let mut r = BinReader::new(&raw);
    let n = r.read_uvarint()? as usize;
    let mut sites = Vec::with_capacity(n);
    let mut prev_idx = 0u32;
    for _ in 0..n {
        let delta = r.read_uvarint()? as u32;
        let site_idx = prev_idx + delta;
        prev_idx = site_idx;
        let s2_cell = r.read_u64()?;
        let lat = e7_to_deg(r.read_i32()?);
        let lon = e7_to_deg(r.read_i32()?);
        let id = r.read_str()?;
        let name = r.read_str()?;
        let category = r.read_str()?;
        let address = r.read_str()?;
        let pjson = r.read_str()?;
        let properties = if pjson.is_empty() {
            JsonValue::Object(serde_json::Map::new())
        } else {
            serde_json::from_str(&pjson)?
        };
        sites.push(OverlaySite {
            site_idx,
            s2_cell,
            id,
            name,
            category,
            address,
            lat,
            lon,
            properties,
        });
    }
    Ok(sites)
}

fn encode_term_block(rows: &[(&String, &Vec<u32>)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 24);
    write_uvarint(&mut out, rows.len() as u64);
    for (term, idxs) in rows {
        write_str(&mut out, term);
        write_uvarint(&mut out, idxs.len() as u64);
        let mut prev = 0u32;
        for &idx in *idxs {
            write_uvarint(&mut out, (idx - prev) as u64);
            prev = idx;
        }
    }
    out
}

pub(crate) fn decode_overlay_term_block(
    comp: &[u8],
    codec: Compression,
    raw_len_hint: usize,
) -> Result<Vec<OverlayTermRow>> {
    let raw = decompress_block(comp, codec, raw_len_hint)?;
    let mut r = BinReader::new(&raw);
    let n = r.read_uvarint()? as usize;
    let mut rows = Vec::with_capacity(n);
    for _ in 0..n {
        let term = r.read_str()?;
        let m = r.read_uvarint()? as usize;
        let mut site_indices = Vec::with_capacity(m);
        let mut prev = 0u32;
        for _ in 0..m {
            prev += r.read_uvarint()? as u32;
            site_indices.push(prev);
        }
        rows.push(OverlayTermRow { term, site_indices });
    }
    Ok(rows)
}

pub(crate) fn decode_overlay_header(buf: &[u8]) -> Result<(Compression, u32, u32, u32)> {
    if buf.len() < OVERLAY_HEADER_SIZE {
        bail!(
            "TXGO header truncated ({} < {OVERLAY_HEADER_SIZE})",
            buf.len()
        );
    }
    if buf[0..8] != MAGIC_OVERLAY {
        bail!("invalid TXGO magic header");
    }
    let comp = Compression::from_u8(buf[8])?;
    let site_count = u32::from_le_bytes(buf[12..16].try_into()?);
    let root_comp_len = u32::from_le_bytes(buf[16..20].try_into()?);
    let root_raw_len = u32::from_le_bytes(buf[20..24].try_into()?);
    Ok((comp, site_count, root_comp_len, root_raw_len))
}

pub(crate) fn decode_overlay_root(
    comp: &[u8],
    codec: Compression,
    raw_len_hint: usize,
) -> Result<OverlayRoot> {
    let raw = decompress_block(comp, codec, raw_len_hint)?;
    let mut r = BinReader::new(&raw);
    let name = r.read_str()?;
    let description = r.read_str()?;
    let min_lat = e7_to_deg(r.read_i32()?);
    let min_lon = e7_to_deg(r.read_i32()?);
    let max_lat = e7_to_deg(r.read_i32()?);
    let max_lon = e7_to_deg(r.read_i32()?);
    let site_count = r.read_uvarint()? as u32;

    let n_sf = r.read_uvarint()? as usize;
    let mut site_fences = Vec::with_capacity(n_sf);
    for _ in 0..n_sf {
        let first_site_idx = r.read_uvarint()? as u32;
        let last_site_idx = r.read_uvarint()? as u32;
        let first_s2 = r.read_u64()?;
        let last_s2 = r.read_u64()?;
        let offset = r.read_uvarint()?;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        site_fences.push(OverlaySiteFence {
            first_site_idx,
            last_site_idx,
            first_s2,
            last_s2,
            block: BlockRef {
                offset,
                comp_len,
                raw_len,
            },
        });
    }

    let n_tf = r.read_uvarint()? as usize;
    let mut term_fences = Vec::with_capacity(n_tf);
    for _ in 0..n_tf {
        let first_key = r.read_str()?;
        let offset = r.read_uvarint()?;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        term_fences.push(StrFence {
            first_key,
            block: BlockRef {
                offset,
                comp_len,
                raw_len,
            },
        });
    }

    Ok(OverlayRoot {
        compression: codec,
        name,
        description,
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        site_count,
        site_fences,
        term_fences,
    })
}

// ---------------------------------------------------------------------------
// Writer (`write_overlay_txg` + CSV/TSV/GeoJSON parser)
// ---------------------------------------------------------------------------

/// Pack a list of private sites into a static HTTP-Range `TXGO` archive.
pub fn write_overlay_txg(
    out_path: &Path,
    overlay_name: &str,
    description: &str,
    inputs: Vec<OverlaySiteInput>,
) -> Result<OverlayWriteStats> {
    let compression = Compression::Deflate;
    let mounted = MountedOverlay::from_inputs(overlay_name, inputs);
    if mounted.sites.is_empty() {
        bail!("no valid overlay sites to pack");
    }

    let (mut min_lat, mut min_lon) = (f64::INFINITY, f64::INFINITY);
    let (mut max_lat, mut max_lon) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for s in &mounted.sites {
        min_lat = min_lat.min(s.lat);
        min_lon = min_lon.min(s.lon);
        max_lat = max_lat.max(s.lat);
        max_lon = max_lon.max(s.lon);
    }

    // Chunk S2-sorted sites into ~16 KiB raw blocks (~128 sites per block).
    struct EncSiteBlk {
        first_idx: u32,
        last_idx: u32,
        first_s2: u64,
        last_s2: u64,
        raw_len: u32,
        comp: Vec<u8>,
    }
    let mut site_blks: Vec<EncSiteBlk> = Vec::new();
    for chunk in mounted.sites.chunks(128) {
        let raw = encode_site_block(chunk)?;
        let comp = compress_block(&raw, compression)?;
        site_blks.push(EncSiteBlk {
            first_idx: chunk.first().unwrap().site_idx,
            last_idx: chunk.last().unwrap().site_idx,
            first_s2: chunk.first().unwrap().s2_cell,
            last_s2: chunk.last().unwrap().s2_cell,
            raw_len: raw.len() as u32,
            comp,
        });
    }

    // Chunk sorted term-posting rows into ~256 terms per block.
    struct EncTermBlk {
        first_key: String,
        raw_len: u32,
        comp: Vec<u8>,
    }
    let term_vec: Vec<(&String, &Vec<u32>)> = mounted.terms.iter().collect();
    let mut term_blks: Vec<EncTermBlk> = Vec::new();
    for chunk in term_vec.chunks(256) {
        let raw = encode_term_block(chunk);
        let comp = compress_block(&raw, compression)?;
        term_blks.push(EncTermBlk {
            first_key: chunk[0].0.clone(),
            raw_len: raw.len() as u32,
            comp,
        });
    }

    let encode_root = |start_offset: u64| -> Result<(Vec<u8>, u32)> {
        let mut cursor = start_offset;
        let mut raw = Vec::with_capacity(site_blks.len() * 32 + term_blks.len() * 24 + 128);
        write_str(&mut raw, overlay_name);
        write_str(&mut raw, description);
        raw.extend_from_slice(&deg_to_e7(min_lat).to_le_bytes());
        raw.extend_from_slice(&deg_to_e7(min_lon).to_le_bytes());
        raw.extend_from_slice(&deg_to_e7(max_lat).to_le_bytes());
        raw.extend_from_slice(&deg_to_e7(max_lon).to_le_bytes());
        write_uvarint(&mut raw, mounted.sites.len() as u64);

        write_uvarint(&mut raw, site_blks.len() as u64);
        for sb in &site_blks {
            write_uvarint(&mut raw, sb.first_idx as u64);
            write_uvarint(&mut raw, sb.last_idx as u64);
            raw.extend_from_slice(&sb.first_s2.to_le_bytes());
            raw.extend_from_slice(&sb.last_s2.to_le_bytes());
            let clen = sb.comp.len() as u32;
            write_uvarint(&mut raw, cursor);
            write_uvarint(&mut raw, clen as u64);
            write_uvarint(&mut raw, sb.raw_len as u64);
            cursor += clen as u64;
        }

        write_uvarint(&mut raw, term_blks.len() as u64);
        for tb in &term_blks {
            write_str(&mut raw, &tb.first_key);
            let clen = tb.comp.len() as u32;
            write_uvarint(&mut raw, cursor);
            write_uvarint(&mut raw, clen as u64);
            write_uvarint(&mut raw, tb.raw_len as u64);
            cursor += clen as u64;
        }

        let raw_len = raw.len() as u32;
        let comp = compress_block(&raw, compression)?;
        Ok((comp, raw_len))
    };

    let (probe_comp, _) = encode_root((OVERLAY_HEADER_SIZE as u64) + 65_536)?;
    let reserved_root = probe_comp.len() + 256;
    let data_start = (OVERLAY_HEADER_SIZE + reserved_root) as u64;
    let (root_comp, root_raw_len) = encode_root(data_start)?;
    if root_comp.len() > reserved_root {
        bail!(
            "TXGO root grew beyond reservation ({} > {reserved_root})",
            root_comp.len()
        );
    }

    let created_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut hdr = [0u8; OVERLAY_HEADER_SIZE];
    hdr[0..8].copy_from_slice(&MAGIC_OVERLAY);
    hdr[8] = compression as u8;
    hdr[12..16].copy_from_slice(&(mounted.sites.len() as u32).to_le_bytes());
    hdr[16..20].copy_from_slice(&(root_comp.len() as u32).to_le_bytes());
    hdr[20..24].copy_from_slice(&root_raw_len.to_le_bytes());
    hdr[24..32].copy_from_slice(&created_unix.to_le_bytes());

    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let file = File::create(out_path)?;
    let mut w = BufWriter::new(file);
    w.write_all(&hdr)?;
    w.write_all(&root_comp)?;
    let pad = reserved_root - root_comp.len();
    if pad > 0 {
        w.write_all(&vec![0u8; pad])?;
    }
    let mut total_bytes = data_start;
    for sb in &site_blks {
        w.write_all(&sb.comp)?;
        total_bytes += sb.comp.len() as u64;
    }
    for tb in &term_blks {
        w.write_all(&tb.comp)?;
        total_bytes += tb.comp.len() as u64;
    }
    w.flush()?;

    Ok(OverlayWriteStats {
        overlay_name: overlay_name.to_string(),
        sites: mounted.sites.len(),
        terms: mounted.terms.len(),
        site_blocks: site_blks.len(),
        term_blocks: term_blks.len(),
        root_bytes: root_comp.len() as u32,
        total_bytes,
    })
}

/// Parse sites from GeoJSON (`FeatureCollection` or `.geojsonl` of `Point`/`Polygon`/`MultiPolygon`).
pub fn parse_overlay_geojson(geojson_str: &str) -> Result<Vec<OverlaySiteInput>> {
    let trimmed = geojson_str.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if let Ok(doc) = serde_json::from_str::<JsonValue>(trimmed) {
        if let Some(arr) = doc.get("features").and_then(|v| v.as_array()) {
            for (idx, feat) in arr.iter().enumerate() {
                if let Some(site) = site_from_geojson_feature(feat, idx) {
                    out.push(site);
                }
            }
        } else if doc.get("type").and_then(|v| v.as_str()) == Some("Feature") {
            if let Some(site) = site_from_geojson_feature(&doc, 0) {
                out.push(site);
            }
        } else if let Some(arr) = doc.as_array() {
            for (idx, item) in arr.iter().enumerate() {
                if let Ok(site) = serde_json::from_value::<OverlaySiteInput>(item.clone()) {
                    out.push(site);
                } else if let Some(site) = site_from_geojson_feature(item, idx) {
                    out.push(site);
                }
            }
        }
    } else {
        for (idx, line) in trimmed.lines().enumerate() {
            let lt = line.trim();
            if lt.is_empty() {
                continue;
            }
            if let Ok(feat) = serde_json::from_str::<JsonValue>(lt) {
                if let Some(site) = site_from_geojson_feature(&feat, idx) {
                    out.push(site);
                }
            }
        }
    }
    Ok(out)
}

fn extract_geojson_point(geom: &JsonValue) -> Option<(f64, f64)> {
    let kind = geom.get("type").and_then(|v| v.as_str())?;
    let coords = geom.get("coordinates")?;
    match kind {
        "Point" => {
            let arr = coords.as_array()?;
            let lon = arr.first()?.as_f64()?;
            let lat = arr.get(1)?.as_f64()?;
            Some((lat, lon))
        }
        "Polygon" => {
            let ring = coords.as_array()?.first()?.as_array()?;
            avg_coord_ring(ring)
        }
        "MultiPolygon" => {
            let ring = coords.as_array()?.first()?.as_array()?.first()?.as_array()?;
            avg_coord_ring(ring)
        }
        "LineString" => {
            let pts = coords.as_array()?;
            avg_coord_ring(pts)
        }
        _ => None,
    }
}

fn avg_coord_ring(pts: &[JsonValue]) -> Option<(f64, f64)> {
    let mut sum_lat = 0.0;
    let mut sum_lon = 0.0;
    let mut n = 0usize;
    for pt in pts {
        if let Some(arr) = pt.as_array() {
            if let (Some(lon), Some(lat)) = (arr.first().and_then(|v| v.as_f64()), arr.get(1).and_then(|v| v.as_f64())) {
                sum_lat += lat;
                sum_lon += lon;
                n += 1;
            }
        }
    }
    (n > 0).then(|| (sum_lat / n as f64, sum_lon / n as f64))
}

fn site_from_geojson_feature(feat: &JsonValue, idx: usize) -> Option<OverlaySiteInput> {
    let (lat, lon) = feat.get("geometry").and_then(extract_geojson_point)?;
    let props = feat
        .get("properties")
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    let pick_str = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(v) = props.get(*k) {
                match v {
                    JsonValue::String(s) if !s.trim().is_empty() => return s.trim().to_string(),
                    JsonValue::Number(n) => return n.to_string(),
                    _ => {}
                }
            }
        }
        String::new()
    };
    let id = feat
        .get("id")
        .and_then(|v| match v {
            JsonValue::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
            JsonValue::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| {
            let pid = pick_str(&["id", "ID", "store_id", "site_id", "code"]);
            if pid.is_empty() {
                format!("site_{idx}")
            } else {
                pid
            }
        });
    let name = {
        let n = pick_str(&["name", "Name", "NAME", "title", "label", "store", "site"]);
        if n.is_empty() {
            id.clone()
        } else {
            n
        }
    };
    let category = pick_str(&["category", "Category", "type", "kind", "layer", "amenity"]);
    let address = pick_str(&["address", "Address", "addr", "street", "location"]);

    Some(OverlaySiteInput {
        id,
        name,
        category,
        address,
        lat,
        lon,
        properties: props,
    })
}

fn split_delimited_row(line: &str, delim: char) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else if c == delim {
            fields.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    fields.push(cur.trim().to_string());
    fields
}

/// Pack a CSV, TSV, GeoJSON, or `.geojsonl` file of sites into a static `TXGO` HTTP-Range archive.
pub fn pack_sites_to_overlay_txg(
    input_path: &Path,
    out_path: &Path,
    overlay_name: &str,
    description: &str,
) -> Result<OverlayWriteStats> {
    let mut raw = String::new();
    let file = File::open(input_path)
        .map_err(|e| anyhow!("failed to open overlay input {}: {e}", input_path.display()))?;
    BufReader::new(file).read_to_string(&mut raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("overlay input file is empty: {}", input_path.display());
    }

    let sites = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        parse_overlay_geojson(trimmed)?
    } else {
        // Parse CSV or TSV with header row.
        let mut lines = BufReader::new(std::io::Cursor::new(trimmed.as_bytes())).lines();
        let header_line = lines
            .next()
            .ok_or_else(|| anyhow!("missing header row in {}", input_path.display()))??;
        let delim = if header_line.contains('\t') { '\t' } else { ',' };
        let headers: Vec<String> = split_delimited_row(&header_line, delim)
            .into_iter()
            .map(|h| h.trim_start_matches('\u{feff}').to_string())
            .collect();
        let lower_headers: Vec<String> = headers.iter().map(|h| h.to_ascii_lowercase()).collect();
        let find_col = |names: &[&str]| -> Option<usize> {
            names
                .iter()
                .find_map(|&n| lower_headers.iter().position(|h| h == n))
        };
        let lat_col = find_col(&["lat", "latitude", "y"])
            .ok_or_else(|| anyhow!("no `lat`/`latitude` column found in {}", input_path.display()))?;
        let lon_col = find_col(&["lon", "lng", "longitude", "x"])
            .ok_or_else(|| anyhow!("no `lon`/`lng`/`longitude` column found in {}", input_path.display()))?;
        let name_col = find_col(&["name", "title", "label", "store", "site"]);
        let id_col = find_col(&["id", "store_id", "site_id", "code"]);
        let cat_col = find_col(&["category", "type", "kind", "layer"]);
        let addr_col = find_col(&["address", "addr", "street", "location"]);

        let mut parsed = Vec::new();
        for (idx, line_res) in lines.enumerate() {
            let line = line_res?;
            if line.trim().is_empty() {
                continue;
            }
            let cols = split_delimited_row(&line, delim);
            let get = |ci: Option<usize>| -> String {
                ci.and_then(|i| cols.get(i))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            let Ok(lat) = get(Some(lat_col)).parse::<f64>() else {
                continue;
            };
            let Ok(lon) = get(Some(lon_col)).parse::<f64>() else {
                continue;
            };
            let id = {
                let v = get(id_col);
                if v.is_empty() {
                    format!("site_{idx}")
                } else {
                    v
                }
            };
            let name = {
                let v = get(name_col);
                if v.is_empty() {
                    id.clone()
                } else {
                    v
                }
            };
            let category = get(cat_col);
            let address = get(addr_col);
            let mut props = serde_json::Map::new();
            for (ci, h) in headers.iter().enumerate() {
                if Some(ci) == Some(lat_col) || Some(ci) == Some(lon_col) {
                    continue;
                }
                if let Some(val) = cols.get(ci) {
                    if !val.is_empty() {
                        props.insert(h.clone(), JsonValue::String(val.clone()));
                    }
                }
            }
            parsed.push(OverlaySiteInput {
                id,
                name,
                category,
                address,
                lat,
                lon,
                properties: JsonValue::Object(props),
            });
        }
        parsed
    };

    write_overlay_txg(out_path, overlay_name, description, sites)
}

// ---------------------------------------------------------------------------
// Sans-I/O Overlay Search / Autocomplete / Reverse / Nearby Helpers
// ---------------------------------------------------------------------------

fn score_overlay_site_for_query(
    site: &OverlaySite,
    query_norm: &str,
    tokens: &[String],
    prefix_mode: bool,
    focus_pt: Option<(f64, f64)>,
) -> Option<f64> {
    if query_norm.is_empty() {
        return None;
    }
    let name_norm = normalize_attribute(&site.name);
    let cat_norm = normalize_attribute(&site.category);
    let addr_norm = normalize_attribute(&site.address);
    let id_norm = site.id.to_ascii_lowercase();
    let combined = format!("{name_norm} {cat_norm} {addr_norm} {id_norm}");

    let exact_name = name_norm == query_norm || id_norm == query_norm;
    let prefix_name = name_norm.starts_with(query_norm);
    let contains_phrase = name_norm.contains(query_norm) || combined.contains(query_norm);

    let mut matched_toks = 0usize;
    let mut fuzzy_toks = 0usize;
    let mut name_tok_hits = 0usize;
    let site_toks: Vec<String> = tokenize(&format!("{} {} {} {}", site.name, site.category, site.address, site.id));
    for qt in tokens {
        if qt.len() < 2 {
            continue;
        }
        let exact_tok = site_toks.iter().any(|st| {
            st == qt || (prefix_mode && st.starts_with(qt.as_str())) || (qt.len() >= 4 && st.starts_with(qt.as_str()))
        });
        if exact_tok {
            matched_toks += 1;
            if name_norm.contains(qt.as_str()) {
                name_tok_hits += 1;
            }
        } else if is_fuzzy_eligible(qt)
            && site_toks
                .iter()
                .any(|st| damerau_levenshtein_bounded(qt, st, 1).is_some())
        {
            fuzzy_toks += 1;
        }
    }

    let sig_tokens = tokens.iter().filter(|t| t.len() >= 2).count().max(1);
    let cov = ((matched_toks as f64) + (fuzzy_toks as f64) * 0.8) / (sig_tokens as f64);

    if !exact_name && !prefix_name && !contains_phrase && cov < 0.5 {
        return None;
    }

    let mut score = 5.5 + cov * 4.5 + (name_tok_hits as f64) * 0.4;
    if exact_name {
        score += 3.5;
    } else if prefix_name {
        score += 2.2;
    } else if contains_phrase {
        score += 1.4;
    }
    if let Some((fla, flo)) = focus_pt {
        let km = haversine_meters(fla, flo, site.lat, site.lon) / 1000.0;
        score += (1.2 / (1.0 + km / 25.0)).clamp(0.0, 1.2);
    }
    Some(score)
}

fn overlay_site_to_hit(
    overlay_name: &str,
    site: &OverlaySite,
    score: f64,
    raw_query: &str,
    prefix_mode: bool,
) -> TxgHit {
    let label = if !site.address.is_empty() {
        format!("{}, {}", site.name, site.address)
    } else if !site.category.is_empty() {
        format!("{} ({})", site.name, site.category)
    } else {
        site.name.clone()
    };
    let highlights = if prefix_mode {
        compute_highlights(&label, raw_query)
    } else {
        Vec::new()
    };
    let layer = if site.category.is_empty() {
        "overlay".to_string()
    } else {
        site.category.to_ascii_lowercase()
    };
    let props = if site.properties.as_object().is_some_and(|m| m.is_empty()) {
        None
    } else {
        Some(site.properties.clone())
    };
    TxgHit {
        label,
        name: site.name.clone(),
        lat: site.lat,
        lon: site.lon,
        layer,
        match_level: "overlay".to_string(),
        confidence: (score / 13.0).clamp(0.45, 0.99),
        score,
        shard_id: format!("overlay:{overlay_name}"),
        housenumber: None,
        unit: None,
        apn: None,
        postcode: None,
        highlights,
        matched_tokens: vec![normalize_attribute(&site.name)],
        conflicting_tokens: Vec::new(),
        components: None,
        bbox: None,
        polygon: None,
        geometry: None,
        zoom: Some(16.0),
        properties: props,
        rank_features: None,
    }
}

/// Collect candidate hits across all mounted in-memory overlays and static `TXGO` overlay paths.
/// Appends any missing `RangeReq`s into `missing` so they fetch in parallel with planet ranges!
pub(crate) fn collect_overlay_search_hits(
    cache: &mut TxgCache,
    raw_query: &str,
    opts: &TxgQueryOptions,
    prefix_mode: bool,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<TxgHit>> {
    if !cache.has_overlays() {
        return Ok(Vec::new());
    }
    let query_norm = normalize_attribute(raw_query);
    let tokens = tokenize(raw_query);
    if query_norm.is_empty() || tokens.is_empty() {
        return Ok(Vec::new());
    }
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let mut hits: Vec<TxgHit> = Vec::new();

    // 1. In-memory mounted overlays (0 RTTs).
    for ov in cache.mounted_overlays() {
        let mut cand_idxs: HashSet<u32> = HashSet::new();
        let mut keys_to_probe: Vec<String> = Vec::new();
        keys_to_probe.push(query_norm.clone());
        for t in &tokens {
            if t.len() >= 2 {
                keys_to_probe.push(t.clone());
            }
        }
        for k in &keys_to_probe {
            if let Some(list) = ov.terms.get(k) {
                for &idx in list.iter().take(64) {
                    cand_idxs.insert(idx);
                }
            }
            if prefix_mode || k.len() >= 3 {
                for (tk, list) in ov.terms.range(k.clone()..) {
                    if !tk.starts_with(k.as_str()) {
                        break;
                    }
                    for &idx in list.iter().take(32) {
                        cand_idxs.insert(idx);
                    }
                    if cand_idxs.len() >= 128 {
                        break;
                    }
                }
            }
        }
        // Small-overlay fallback scan (handles typos even on first-char swap for <= 5,000 sites).
        if cand_idxs.is_empty() && ov.sites.len() <= 5_000 {
            for s in &ov.sites {
                if let Some(score) =
                    score_overlay_site_for_query(s, &query_norm, &tokens, prefix_mode, focus_pt)
                {
                    hits.push(overlay_site_to_hit(&ov.name, s, score, raw_query, prefix_mode));
                }
            }
        } else {
            for idx in cand_idxs {
                if let Some(s) = ov.sites.get(idx as usize) {
                    if let Some(score) =
                        score_overlay_site_for_query(s, &query_norm, &tokens, prefix_mode, focus_pt)
                    {
                        hits.push(overlay_site_to_hit(&ov.name, s, score, raw_query, prefix_mode));
                    }
                }
            }
        }
    }

    // 2. Static `TXGO` HTTP-Range overlays.
    let paths: Vec<String> = cache.overlay_paths().to_vec();
    for path in paths {
        let Some(root) = cache.ensure_overlay(&path, missing)? else {
            continue;
        };
        let mut keys: Vec<String> = Vec::new();
        keys.push(query_norm.clone());
        for t in &tokens {
            if t.len() >= 2 && !keys.contains(t) {
                keys.push(t.clone());
            }
        }
        let mut term_blocks: Vec<BlockRef> = Vec::new();
        for k in &keys {
            if prefix_mode {
                for f in find_str_prefix_fences(&root.term_fences, k, 2) {
                    if !term_blocks.contains(&f.block) {
                        term_blocks.push(f.block);
                    }
                }
            } else if let Some(f) = find_str_fence(&root.term_fences, k) {
                if !term_blocks.contains(&f.block) {
                    term_blocks.push(f.block);
                }
            }
        }

        let mut loaded_terms: HashMap<u64, std::sync::Arc<Vec<OverlayTermRow>>> = HashMap::new();
        let mut blk_missing = false;
        for bref in term_blocks {
            if let Some(rows) =
                cache.get_overlay_term_block(&path, root.compression, bref, missing)?
            {
                loaded_terms.insert(bref.offset, rows);
            } else {
                blk_missing = true;
            }
        }
        if blk_missing {
            continue;
        }

        let mut cand_idxs: Vec<u32> = Vec::new();
        for k in &keys {
            let mut found_exact = false;
            for rows in loaded_terms.values() {
                if prefix_mode {
                    let start = rows.partition_point(|r| r.term.as_str() < k.as_str());
                    for r in &rows[start..] {
                        if !r.term.starts_with(k.as_str()) {
                            break;
                        }
                        found_exact = true;
                        cand_idxs.extend(r.site_indices.iter().take(32));
                        if cand_idxs.len() >= 64 {
                            break;
                        }
                    }
                } else if let Ok(pos) = rows.binary_search_by(|r| r.term.as_str().cmp(k.as_str())) {
                    found_exact = true;
                    cand_idxs.extend(rows[pos].site_indices.iter().take(48));
                }
            }
            if !found_exact && is_fuzzy_eligible(k) {
                for rows in loaded_terms.values() {
                    if let Some((pos, _, _, _)) = fuzzy_find_in_sorted_rows_weighted(
                        rows,
                        k,
                        |r| r.term.as_str(),
                        |r| r.site_indices.len() as u64,
                    ) {
                        cand_idxs.extend(rows[pos].site_indices.iter().take(32));
                    }
                }
            }
        }
        cand_idxs.sort_unstable();
        cand_idxs.dedup();
        cand_idxs.truncate(32);

        let mut site_blocks: Vec<BlockRef> = Vec::new();
        for &idx in &cand_idxs {
            if let Some(sf) = root.find_site_block_by_idx(idx) {
                if !site_blocks.contains(&sf.block) {
                    site_blocks.push(sf.block);
                }
            }
        }
        let mut sites_loaded: Vec<OverlaySite> = Vec::new();
        let mut s_missing = false;
        for bref in site_blocks {
            if let Some(rows) =
                cache.get_overlay_site_block(&path, root.compression, bref, missing)?
            {
                for s in rows.iter() {
                    if cand_idxs.binary_search(&s.site_idx).is_ok() {
                        sites_loaded.push(s.clone());
                    }
                }
            } else {
                s_missing = true;
            }
        }
        if s_missing {
            continue;
        }
        for s in &sites_loaded {
            if let Some(score) =
                score_overlay_site_for_query(s, &query_norm, &tokens, prefix_mode, focus_pt)
            {
                hits.push(overlay_site_to_hit(&root.name, s, score, raw_query, prefix_mode));
            }
        }
    }

    Ok(hits)
}

/// Collect nearby overlay sites within `radius_m` of `(lat, lon)` across both in-memory
/// mounted overlays and static `TXGO` HTTP-Range overlays.
pub(crate) fn collect_overlay_sites_in_radius(
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    radius_m: f64,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<(String, OverlaySite, f64)>> {
    if !cache.has_overlays() {
        return Ok(Vec::new());
    }
    let cap = cover_point(lat, lon, radius_m.clamp(50.0, 50_000.0), 12);
    let mut out: Vec<(String, OverlaySite, f64)> = Vec::new();

    // 1. In-memory mounted overlays.
    for ov in cache.mounted_overlays() {
        let mut seen: HashSet<u32> = HashSet::new();
        for &c in cap.cells() {
            let cid = CellId(c);
            for s in ov.sites_in_s2_range(cid.range_min().0, cid.range_max().0) {
                if seen.insert(s.site_idx) {
                    let d = haversine_meters(lat, lon, s.lat, s.lon);
                    if d <= radius_m {
                        out.push((ov.name.clone(), s.clone(), d));
                    }
                }
            }
        }
    }

    // 2. Static `TXGO` HTTP-Range overlays.
    let paths: Vec<String> = cache.overlay_paths().to_vec();
    for path in paths {
        let Some(root) = cache.ensure_overlay(&path, missing)? else {
            continue;
        };
        // Quick bbox reject before fetching any site blocks (latitude-corrected longitude pad!).
        let deg_pad = (radius_m / 111_000.0) * 1.3;
        let lon_pad = deg_pad / lat.to_radians().cos().abs().max(0.05);
        if lat + deg_pad < root.min_lat
            || lat - deg_pad > root.max_lat
            || lon + lon_pad < root.min_lon
            || lon - lon_pad > root.max_lon
        {
            continue;
        }
        let mut fences: Vec<OverlaySiteFence> = Vec::new();
        for &c in cap.cells() {
            let cid = CellId(c);
            for sf in root.find_site_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 8) {
                if fences.len() < 16 && !fences.iter().any(|x| x.block.offset == sf.block.offset) {
                    fences.push(sf);
                }
            }
        }
        let mut seen: HashSet<u32> = HashSet::new();
        for sf in fences {
            if let Some(rows) =
                cache.get_overlay_site_block(&path, root.compression, sf.block, missing)?
            {
                for s in rows.iter() {
                    if seen.insert(s.site_idx) {
                        let d = haversine_meters(lat, lon, s.lat, s.lon);
                        if d <= radius_m {
                            out.push((root.name.clone(), s.clone(), d));
                        }
                    }
                }
            }
        }
    }

    Ok(out)
}

/// Helper to convert nearby overlay hits into `TxgReverseHit` entries inside `step_reverse`.
pub(crate) fn collect_overlay_reverse_hits(
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    radius_m: f64,
    missing: &mut Vec<RangeReq>,
) -> Result<Vec<(u8, f64, TxgReverseHit)>> {
    let sites = collect_overlay_sites_in_radius(cache, lat, lon, radius_m, missing)?;
    let mut out = Vec::with_capacity(sites.len());
    for (ov_name, s, d) in sites {
        let label = if !s.address.is_empty() {
            format!("{}, {}", s.name, s.address)
        } else {
            s.name.clone()
        };
        let layer = if s.category.is_empty() {
            "overlay".to_string()
        } else {
            s.category.to_ascii_lowercase()
        };
        let tier = if d <= 30.0 { 1 } else { 2 };
        let conf = (0.94 - d / 400.0).clamp(0.55, 0.96);
        let props = if s.properties.as_object().is_some_and(|m| m.is_empty()) {
            None
        } else {
            Some(s.properties)
        };
        out.push((
            tier,
            d,
            TxgReverseHit {
                label,
                name: s.name,
                lat: s.lat,
                lon: s.lon,
                layer,
                match_level: "overlay".to_string(),
                distance_m: (d * 10.0).round() / 10.0,
                confidence: (conf * 1000.0).round() / 1000.0,
                shard_id: format!("overlay:{ov_name}"),
                housenumber: None,
                apn: None,
                components: crate::query::TxgComponents::default(),
                properties: props,
            },
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryRangeSource;

    #[test]
    fn overlay_txgo_pack_search_and_radius_lookup() {
        let tmp_csv = std::env::temp_dir().join(format!(
            "texspace_overlay_test_{}.csv",
            std::process::id()
        ));
        let tmp_txg = std::env::temp_dir().join(format!(
            "texspace_overlay_test_{}.txg",
            std::process::id()
        ));
        let csv = "\
id,name,category,address,lat,lon,hours
WH-01,Acme Mission Warehouse,warehouse,\"4850 Mission St, San Francisco, CA\",37.7209,-122.4371,24/7
EV-02,Acme Supercharger Palo Alto,charger,\"2750 Middlefield Rd, Palo Alto, CA\",37.4342,-122.1325,06:00-23:00
ST-03,Acme London Flagship,store,\"12 Whitehall, London\",51.5045,-0.1260,09:00-21:00
";
        std::fs::write(&tmp_csv, csv).unwrap();
        let stats = pack_sites_to_overlay_txg(&tmp_csv, &tmp_txg, "acme", "Acme Corp Sites").unwrap();
        assert_eq!(stats.sites, 3);
        assert!(stats.total_bytes < 4096);

        let bytes = std::fs::read(&tmp_txg).unwrap();
        let mut src = MemoryRangeSource::default();
        src.insert("acme.txg", bytes);

        let mut cache = TxgCache::new();
        cache.add_overlay_path("acme.txg");

        // Search via static TXGO (1 RTT because < 64 KB!).
        let hits = crate::run_sync(&mut cache, &src, |c| {
            let mut missing = Vec::new();
            let h = collect_overlay_search_hits(
                c,
                "Acme Mission Warehouse",
                &TxgQueryOptions::default(),
                false,
                &mut missing,
            )?;
            if !missing.is_empty() {
                Ok(crate::Step::NeedRanges(missing))
            } else {
                Ok(crate::Step::Done(h))
            }
        })
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "Acme Mission Warehouse");
        assert_eq!(hits[0].shard_id, "overlay:acme");
        assert_eq!(
            hits[0].properties.as_ref().unwrap()["hours"].as_str(),
            Some("24/7")
        );

        // Radius lookup near 4865 Mission St finds WH-01 only (~65m away).
        let near = crate::run_sync(&mut cache, &src, |c| {
            let mut missing = Vec::new();
            let res = collect_overlay_sites_in_radius(c, 37.72047, -122.43765, 500.0, &mut missing)?;
            if !missing.is_empty() {
                Ok(crate::Step::NeedRanges(missing))
            } else {
                Ok(crate::Step::Done(res))
            }
        })
        .unwrap();
        assert_eq!(near.len(), 1);
        assert_eq!(near[0].1.id, "WH-01");
        assert!(near[0].2 < 100.0);

        let _ = std::fs::remove_file(&tmp_csv);
        let _ = std::fs::remove_file(&tmp_txg);
    }
}
