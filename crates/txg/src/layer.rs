//! Universal Serverless Spatial Join Archive (`*.txg`, magic `TXGL`) — "PMTiles for Point-in-Polygon".
//!
//! Packs any GeoJSON `FeatureCollection` (or newline-delimited `.geojsonl`) of `Polygon` / `MultiPolygon`
//! features with arbitrary JSON properties (Census Tracts / FIPS, Congressional Districts, School Districts,
//! FEMA Flood Zones, Sales Territories, Delivery Zones, etc.) into a single static HTTP-Range file:
//!
//! 1. One 64 KB probe loads the compressed root bbox directory.
//! 2. One parallel HTTP `206 Partial Content` round fetches only the 1–3 candidate feature blocks
//!    overlapping `(lat, lon)` — each block bundles BOTH delta-E7 geometry and JSON properties.
//! 3. Exact `geo::Contains` verification (exterior + holes) returns matching features in 1–2 RTTs, $0 servers.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use anyhow::{Result, anyhow, bail};
use geo::{BoundingRect, Contains, Coord, Geometry, LineString, MultiPolygon, Point, Polygon, Simplify};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use texspace_spatial::{
    SpatialEncoding, encode_spatial, geometry_to_compact_geojson, haversine_meters,
};

use crate::codec::*;
use crate::query::{
    RangeReq, RangeStats, Step, TxgCache, TxgReverseHit, TxgTarget, step_reverse,
};
use crate::tz::{TxgTimezoneResponse, step_timezone};

pub const MAGIC_LAYER: [u8; 8] = *b"TXGL\x01\x00\x00\x00";
pub const LAYER_HEADER_SIZE: usize = 32;
pub const LAYER_INITIAL_PROBE_BYTES: u32 = 65_536;

/// Input polygon/multipolygon feature for [`write_layer_txg`].
#[derive(Clone, Debug)]
pub struct LayerFeatureInput {
    pub id: String,
    pub properties: JsonValue,
    pub polygons: Vec<Polygon<f64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayerWriteStats {
    pub layer_name: String,
    pub features: usize,
    pub polygons: usize,
    pub root_bytes: u32,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct LayerFeatureMeta {
    pub id: String,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub(crate) struct LayerRoot {
    pub compression: Compression,
    pub layer_name: String,
    pub description: String,
    pub features: Vec<LayerFeatureMeta>,
}

#[derive(Clone, Debug)]
pub(crate) struct DecodedLayerFeature {
    pub properties: JsonValue,
    pub polygons: Vec<Polygon<f64>>,
}

/// One matched polygon feature returned by [`step_layer_lookup`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgLayerMatch {
    pub id: String,
    pub properties: JsonValue,
    /// `[min_lat, min_lon, max_lat, max_lon]`
    pub bbox: [f64; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geometry: Option<JsonValue>,
}

/// Result of a serverless point-in-polygon lookup against a `TXGL` archive.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgLayerResponse {
    pub layer: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub lat: f64,
    pub lon: f64,
    pub count: usize,
    pub matches: Vec<TxgLayerMatch>,
    pub range_stats: RangeStats,
}

/// Specification for parallel multi-source [`step_enrich`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgEnrichSpec {
    #[serde(default)]
    pub reverse: bool,
    #[serde(default)]
    pub timezone: bool,
    #[serde(default)]
    pub spatial: bool,
    #[serde(default)]
    pub tz_path: Option<String>,
    #[serde(default)]
    pub timestamp: Option<i64>,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default)]
    pub include_geometry: bool,
}

impl Default for TxgEnrichSpec {
    fn default() -> Self {
        Self {
            reverse: true,
            timezone: true,
            spatial: false,
            tz_path: None,
            timestamp: None,
            layers: Vec::new(),
            include_geometry: false,
        }
    }
}

/// Unified multi-layer enrichment response from [`step_enrich`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgEnrichResponse {
    pub lat: f64,
    pub lon: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverse: Option<TxgReverseHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<TxgTimezoneResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spatial: Option<SpatialEncoding>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub layers: BTreeMap<String, Vec<TxgLayerMatch>>,
    pub range_stats: RangeStats,
}

// ---------------------------------------------------------------------------
// Compact Delta-E7 Feature Block Codec (JSON properties + 1..N Polygons)
// ---------------------------------------------------------------------------

fn encode_ring(out: &mut Vec<u8>, ring: &LineString<f64>) {
    let coords = &ring.0;
    write_uvarint(out, coords.len() as u64);
    let mut prev_lat = 0i32;
    let mut prev_lon = 0i32;
    for c in coords {
        let la = deg_to_e7(c.y);
        let lo = deg_to_e7(c.x);
        write_svarint(out, (la - prev_lat) as i64);
        write_svarint(out, (lo - prev_lon) as i64);
        prev_lat = la;
        prev_lon = lo;
    }
}

fn decode_ring(r: &mut BinReader<'_>) -> Result<LineString<f64>> {
    let n = r.read_uvarint()? as usize;
    let mut pts = Vec::with_capacity(n);
    let mut prev_lat = 0i32;
    let mut prev_lon = 0i32;
    for _ in 0..n {
        prev_lat += r.read_svarint()? as i32;
        prev_lon += r.read_svarint()? as i32;
        pts.push(Coord {
            x: e7_to_deg(prev_lon),
            y: e7_to_deg(prev_lat),
        });
    }
    Ok(LineString(pts))
}

fn encode_feature_block(props: &JsonValue, polys: &[Polygon<f64>]) -> Result<Vec<u8>> {
    let json = serde_json::to_string(props)?;
    let mut out = Vec::with_capacity(json.len() + polys.len() * 128);
    write_str(&mut out, &json);
    write_uvarint(&mut out, polys.len() as u64);
    for poly in polys {
        encode_ring(&mut out, poly.exterior());
        write_uvarint(&mut out, poly.interiors().len() as u64);
        for hole in poly.interiors() {
            encode_ring(&mut out, hole);
        }
    }
    Ok(out)
}

pub(crate) fn decode_feature_block(
    comp: &[u8],
    codec: Compression,
    raw_len_hint: usize,
) -> Result<DecodedLayerFeature> {
    let raw = decompress_block(comp, codec, raw_len_hint)?;
    let mut r = BinReader::new(&raw);
    let json_str = r.read_str()?;
    let properties: JsonValue = if json_str.is_empty() {
        JsonValue::Object(serde_json::Map::new())
    } else {
        serde_json::from_str(&json_str)?
    };
    let n_polys = r.read_uvarint()? as usize;
    let mut polygons = Vec::with_capacity(n_polys);
    for _ in 0..n_polys {
        let ext = decode_ring(&mut r)?;
        let n_holes = r.read_uvarint()? as usize;
        let mut holes = Vec::with_capacity(n_holes);
        for _ in 0..n_holes {
            holes.push(decode_ring(&mut r)?);
        }
        polygons.push(Polygon::new(ext, holes));
    }
    Ok(DecodedLayerFeature {
        properties,
        polygons,
    })
}

pub(crate) fn decode_layer_header(buf: &[u8]) -> Result<(Compression, u32, u32, u32)> {
    if buf.len() < LAYER_HEADER_SIZE {
        bail!("TXGL header truncated ({} < {LAYER_HEADER_SIZE})", buf.len());
    }
    if buf[0..8] != MAGIC_LAYER {
        bail!("invalid TXGL magic header");
    }
    let comp = Compression::from_u8(buf[8])?;
    let feature_count = u32::from_le_bytes(buf[12..16].try_into()?);
    let root_comp_len = u32::from_le_bytes(buf[16..20].try_into()?);
    let root_raw_len = u32::from_le_bytes(buf[20..24].try_into()?);
    Ok((comp, feature_count, root_comp_len, root_raw_len))
}

pub(crate) fn decode_layer_root(
    comp: &[u8],
    codec: Compression,
    raw_len_hint: usize,
) -> Result<LayerRoot> {
    let raw = decompress_block(comp, codec, raw_len_hint)?;
    let mut r = BinReader::new(&raw);
    let layer_name = r.read_str()?;
    let description = r.read_str()?;
    let n_feats = r.read_uvarint()? as usize;
    let mut features = Vec::with_capacity(n_feats);
    for _ in 0..n_feats {
        let id = r.read_str()?;
        let min_lat = e7_to_deg(r.read_i32()?);
        let min_lon = e7_to_deg(r.read_i32()?);
        let max_lat = e7_to_deg(r.read_i32()?);
        let max_lon = e7_to_deg(r.read_i32()?);
        let offset = r.read_uvarint()?;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        features.push(LayerFeatureMeta {
            id,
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
    Ok(LayerRoot {
        compression: codec,
        layer_name,
        description,
        features,
    })
}

// ---------------------------------------------------------------------------
// Writer (`write_layer_txg` + GeoJSON / GeoJSONL packer)
// ---------------------------------------------------------------------------

/// Pack a slice of polygon/multipolygon features into a static HTTP-Range `TXGL` archive.
pub fn write_layer_txg(
    out_path: &Path,
    layer_name: &str,
    description: &str,
    features: &[LayerFeatureInput],
    simplify_eps: Option<f64>,
) -> Result<LayerWriteStats> {
    let compression = Compression::Deflate;

    struct EncFeat {
        id: String,
        min_lat_e7: i32,
        min_lon_e7: i32,
        max_lat_e7: i32,
        max_lon_e7: i32,
        area: f64,
        raw_len: u32,
        comp: Vec<u8>,
    }

    let mut enc: Vec<EncFeat> = Vec::with_capacity(features.len());
    let mut total_polys = 0usize;

    for f in features {
        let mut polys: Vec<Polygon<f64>> = Vec::with_capacity(f.polygons.len());
        let mut min_lat = f64::INFINITY;
        let mut min_lon = f64::INFINITY;
        let mut max_lat = f64::NEG_INFINITY;
        let mut max_lon = f64::NEG_INFINITY;

        for p in &f.polygons {
            let simp = match simplify_eps {
                Some(eps) if eps > 0.0 => {
                    let s = p.simplify(&eps);
                    if s.exterior().0.len() >= 4 { s } else { p.clone() }
                }
                _ => p.clone(),
            };
            if let Some(rect) = simp.bounding_rect() {
                min_lat = min_lat.min(rect.min().y);
                min_lon = min_lon.min(rect.min().x);
                max_lat = max_lat.max(rect.max().y);
                max_lon = max_lon.max(rect.max().x);
                polys.push(simp);
            }
        }
        if polys.is_empty() || !min_lat.is_finite() {
            continue;
        }
        total_polys += polys.len();
        let raw = encode_feature_block(&f.properties, &polys)?;
        let comp = compress_block(&raw, compression)?;
        let area = ((max_lat - min_lat).max(1e-6)) * ((max_lon - min_lon).max(1e-6));
        enc.push(EncFeat {
            id: f.id.clone(),
            min_lat_e7: deg_to_e7(min_lat),
            min_lon_e7: deg_to_e7(min_lon),
            max_lat_e7: deg_to_e7(max_lat),
            max_lon_e7: deg_to_e7(max_lon),
            area,
            raw_len: raw.len() as u32,
            comp,
        });
    }

    // Sort smallest bbox first so nested zones match ahead of larger enclosing zones.
    enc.sort_by(|a, b| a.area.total_cmp(&b.area));

    let encode_root = |start_offset: u64| -> Result<(Vec<u8>, u32)> {
        let mut cursor = start_offset;
        let mut raw = Vec::with_capacity(enc.len() * 40 + 64);
        write_str(&mut raw, layer_name);
        write_str(&mut raw, description);
        write_uvarint(&mut raw, enc.len() as u64);
        for ef in &enc {
            write_str(&mut raw, &ef.id);
            raw.extend_from_slice(&ef.min_lat_e7.to_le_bytes());
            raw.extend_from_slice(&ef.min_lon_e7.to_le_bytes());
            raw.extend_from_slice(&ef.max_lat_e7.to_le_bytes());
            raw.extend_from_slice(&ef.max_lon_e7.to_le_bytes());
            let clen = ef.comp.len() as u32;
            write_uvarint(&mut raw, cursor);
            write_uvarint(&mut raw, clen as u64);
            write_uvarint(&mut raw, ef.raw_len as u64);
            cursor += clen as u64;
        }
        let raw_len = raw.len() as u32;
        let comp = compress_block(&raw, compression)?;
        Ok((comp, raw_len))
    };

    // Two-pass exact reservation (never mutates the deflate stream!).
    let (probe_comp, _) = encode_root((LAYER_HEADER_SIZE as u64) + 65_536)?;
    let reserved_root = probe_comp.len() + 256;
    let data_start = (LAYER_HEADER_SIZE + reserved_root) as u64;
    let (root_comp, root_raw_len) = encode_root(data_start)?;
    if root_comp.len() > reserved_root {
        bail!(
            "TXGL root grew beyond reservation ({} > {reserved_root})",
            root_comp.len()
        );
    }

    let created_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut hdr = [0u8; LAYER_HEADER_SIZE];
    hdr[0..8].copy_from_slice(&MAGIC_LAYER);
    hdr[8] = compression as u8;
    hdr[12..16].copy_from_slice(&(enc.len() as u32).to_le_bytes());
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
    for ef in &enc {
        w.write_all(&ef.comp)?;
        total_bytes += ef.comp.len() as u64;
    }
    w.flush()?;

    Ok(LayerWriteStats {
        layer_name: layer_name.to_string(),
        features: enc.len(),
        polygons: total_polys,
        root_bytes: root_comp.len() as u32,
        total_bytes,
    })
}

fn parse_geojson_ring(val: &JsonValue) -> Option<LineString<f64>> {
    let arr = val.as_array()?;
    let mut coords = Vec::with_capacity(arr.len());
    for pt in arr {
        let p = pt.as_array()?;
        let lon = p.first()?.as_f64()?;
        let lat = p.get(1)?.as_f64()?;
        coords.push(Coord { x: lon, y: lat });
    }
    if coords.len() >= 4 {
        Some(LineString(coords))
    } else {
        None
    }
}

fn parse_geojson_polygons(geom: &JsonValue) -> Vec<Polygon<f64>> {
    let kind = geom.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let Some(coords) = geom.get("coordinates").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match kind {
        "Polygon" => {
            if let Some(ext) = coords.first().and_then(parse_geojson_ring) {
                let holes: Vec<LineString<f64>> = coords
                    .iter()
                    .skip(1)
                    .filter_map(parse_geojson_ring)
                    .collect();
                out.push(Polygon::new(ext, holes));
            }
        }
        "MultiPolygon" => {
            for poly_val in coords {
                if let Some(rings) = poly_val.as_array() {
                    if let Some(ext) = rings.first().and_then(parse_geojson_ring) {
                        let holes: Vec<LineString<f64>> = rings
                            .iter()
                            .skip(1)
                            .filter_map(parse_geojson_ring)
                            .collect();
                        out.push(Polygon::new(ext, holes));
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn extract_feature_from_json(
    feat: &JsonValue,
    idx: usize,
    id_prop: Option<&str>,
) -> Option<LayerFeatureInput> {
    let geom = feat.get("geometry")?;
    let polygons = parse_geojson_polygons(geom);
    if polygons.is_empty() {
        return None;
    }
    let properties = feat
        .get("properties")
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(serde_json::Map::new()));
    let id = id_prop
        .and_then(|k| properties.get(k))
        .and_then(|v| match v {
            JsonValue::String(s) if !s.is_empty() => Some(s.clone()),
            JsonValue::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .or_else(|| {
            feat.get("id").and_then(|v| match v {
                JsonValue::String(s) if !s.is_empty() => Some(s.clone()),
                JsonValue::Number(n) => Some(n.to_string()),
                _ => None,
            })
        })
        .or_else(|| {
            ["id", "GEOID", "geoid", "code", "name", "NAME"]
                .iter()
                .find_map(|k| properties.get(*k).and_then(|v| v.as_str()).map(|s| s.to_string()))
        })
        .unwrap_or_else(|| format!("f_{idx}"));

    Some(LayerFeatureInput {
        id,
        properties,
        polygons,
    })
}

/// Pack a standard GeoJSON `FeatureCollection` or newline-delimited `.geojsonl` file into a `TXGL` archive.
pub fn pack_geojson_to_layer_txg(
    input_path: &Path,
    out_path: &Path,
    layer_name: &str,
    description: &str,
    id_prop: Option<&str>,
    simplify_eps: Option<f64>,
) -> Result<LayerWriteStats> {
    let mut raw = String::new();
    let file = File::open(input_path)
        .map_err(|e| anyhow!("failed to open GeoJSON {}: {e}", input_path.display()))?;
    let mut reader = BufReader::new(file);
    let mut features = Vec::new();

    // Peek first non-whitespace byte to detect FeatureCollection vs newline-delimited GeoJSONL.
    reader.read_to_string(&mut raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("input GeoJSON file is empty: {}", input_path.display());
    }

    if let Ok(doc) = serde_json::from_str::<JsonValue>(trimmed) {
        if let Some(arr) = doc.get("features").and_then(|v| v.as_array()) {
            for (idx, feat) in arr.iter().enumerate() {
                if let Some(f) = extract_feature_from_json(feat, idx, id_prop) {
                    features.push(f);
                }
            }
        } else if doc.get("type").and_then(|v| v.as_str()) == Some("Feature") {
            if let Some(f) = extract_feature_from_json(&doc, 0, id_prop) {
                features.push(f);
            }
        }
    } else {
        // Parse as newline-delimited GeoJSON (`.geojsonl` / `.ndjson`)
        let cursor = std::io::Cursor::new(trimmed.as_bytes());
        for (idx, line_res) in BufReader::new(cursor).lines().enumerate() {
            let line = line_res?;
            let lt = line.trim();
            if lt.is_empty() {
                continue;
            }
            if let Ok(feat) = serde_json::from_str::<JsonValue>(lt) {
                if let Some(f) = extract_feature_from_json(&feat, idx, id_prop) {
                    features.push(f);
                }
            }
        }
    }

    if features.is_empty() {
        bail!("no Polygon/MultiPolygon features found in {}", input_path.display());
    }
    write_layer_txg(out_path, layer_name, description, &features, simplify_eps)
}

// ---------------------------------------------------------------------------
// Sans-I/O Point-in-Polygon Query & Parallel Multi-Source Enrich
// ---------------------------------------------------------------------------

fn point_to_linestring_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let (a_lo, a_la) = (w[0].x, w[0].y);
        let (b_lo, b_la) = (w[1].x, w[1].y);
        let dx = (b_lo - a_lo) * cos_lat;
        let dy = b_la - a_la;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a_lo) * cos_lat * dx + (lat - a_la) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let pla = a_la + t * (b_la - a_la);
        let plo = a_lo + t * (b_lo - a_lo);
        best = best.min(haversine_meters(lat, lon, pla, plo));
    }
    best
}

pub(crate) fn step_layer_lookup_inner(
    layer_path: &str,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    include_geometry: bool,
    max_matches: usize,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<(String, String, Vec<TxgLayerMatch>)>> {
    let Some(root) = cache.ensure_layer(layer_path, missing)? else {
        return Ok(None);
    };

    // Pass 1 (strict bbox): only fetch polygons whose strict bounding box contains `(lat, lon)`!
    // Prevents over-fetching neighboring polygons on interior points.
    let strict_cands: Vec<LayerFeatureMeta> = root
        .features
        .iter()
        .filter(|f| lat >= f.min_lat && lat <= f.max_lat && lon >= f.min_lon && lon <= f.max_lon)
        .cloned()
        .collect();

    let mut decoded: Vec<(LayerFeatureMeta, std::sync::Arc<DecodedLayerFeature>)> = Vec::new();
    for meta in &strict_cands {
        if let Some(feat) =
            cache.get_layer_feature(layer_path, root.compression, meta.block, missing)?
        {
            decoded.push((meta.clone(), feat));
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    let pt = Point::new(lon, lat);
    let mut matches = Vec::new();
    let make_match = |meta: &LayerFeatureMeta, feat: &DecodedLayerFeature| -> TxgLayerMatch {
        let geometry = if include_geometry {
            let g = if feat.polygons.len() == 1 {
                Geometry::Polygon(feat.polygons[0].clone())
            } else {
                Geometry::MultiPolygon(MultiPolygon(feat.polygons.clone()))
            };
            geometry_to_compact_geojson(&g, 16)
        } else {
            None
        };
        TxgLayerMatch {
            id: meta.id.clone(),
            properties: feat.properties.clone(),
            bbox: [meta.min_lat, meta.min_lon, meta.max_lat, meta.max_lon],
            geometry,
        }
    };

    for (meta, feat) in &decoded {
        if feat.polygons.iter().any(|p| p.contains(&pt)) {
            matches.push(make_match(meta, feat));
            if max_matches > 0 && matches.len() >= max_matches {
                break;
            }
        }
    }

    // Pass 2 (conditional coastal / simplified-border fallback): ONLY when strict PIP missed,
    // fetch padded neighbor candidates (with `1/cos(lat)` longitude scaling) and snap strictly
    // within 750 m of an exterior ring.
    if matches.is_empty() {
        const COASTAL_PAD_DEG: f64 = 0.008;
        let lon_pad = COASTAL_PAD_DEG / lat.to_radians().cos().abs().max(0.05);
        let pad_cands: Vec<LayerFeatureMeta> = root
            .features
            .iter()
            .filter(|f| {
                let in_strict =
                    lat >= f.min_lat && lat <= f.max_lat && lon >= f.min_lon && lon <= f.max_lon;
                !in_strict
                    && lat >= f.min_lat - COASTAL_PAD_DEG
                    && lat <= f.max_lat + COASTAL_PAD_DEG
                    && lon >= f.min_lon - lon_pad
                    && lon <= f.max_lon + lon_pad
            })
            .cloned()
            .collect();
        for meta in pad_cands {
            if let Some(feat) =
                cache.get_layer_feature(layer_path, root.compression, meta.block, missing)?
            {
                decoded.push((meta, feat));
            }
        }
        if !missing.is_empty() {
            return Ok(None);
        }

        let mut best: Option<(f64, usize)> = None;
        for (idx, (_, feat)) in decoded.iter().enumerate() {
            let mut min_d = f64::INFINITY;
            for poly in &feat.polygons {
                let d_ext = point_to_linestring_m(lat, lon, poly.exterior());
                if d_ext < min_d {
                    min_d = d_ext;
                }
            }
            if min_d <= 750.0 && best.is_none_or(|(bd, _)| min_d < bd) {
                best = Some((min_d, idx));
            }
        }
        if let Some((_, idx)) = best {
            let (meta, feat) = &decoded[idx];
            matches.push(make_match(meta, feat));
        }
    }

    Ok(Some((root.layer_name.clone(), root.description.clone(), matches)))
}

/// Sans-I/O point-in-polygon lookup against any static `TXGL` polygon archive (`1–2` RTTs cold, `0–1` warm).
pub fn step_layer_lookup(
    layer_path: &str,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    include_geometry: bool,
    max_matches: usize,
) -> Result<Step<TxgLayerResponse>> {
    let mut missing = Vec::new();
    let Some((layer, description, matches)) = step_layer_lookup_inner(
        layer_path,
        cache,
        lat,
        lon,
        include_geometry,
        max_matches,
        &mut missing,
    )?
    else {
        return Ok(Step::NeedRanges(missing));
    };
    Ok(Step::Done(TxgLayerResponse {
        layer,
        description,
        lat,
        lon,
        count: matches.len(),
        matches,
        range_stats: cache.take_query_stats(),
    }))
}

/// Unified parallel Sans-I/O spatial enrichment: reverse geocode + timezone (`tz.txg`) + spatial
/// grid encoding + arbitrary static `TXGL` polygon layers, all coalesced into parallel RTT batches.
pub fn step_enrich(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    spec: &TxgEnrichSpec,
) -> Result<Step<TxgEnrichResponse>> {
    let mut all_missing: Vec<RangeReq> = Vec::new();
    let mut push_unique = |reqs: Vec<RangeReq>| {
        for r in reqs {
            if !all_missing.contains(&r) {
                all_missing.push(r);
            }
        }
    };

    // 1. Optional reverse geocode (keep stats intact by snapshotting / restoring via cache).
    let mut rev_hit: Option<TxgReverseHit> = None;
    if spec.reverse {
        match step_reverse(target, cache, lat, lon, 1)? {
            Step::NeedRanges(reqs) => push_unique(reqs),
            Step::Done(resp) => {
                // `step_reverse` calls `take_query_stats()`; restore accumulated stats into cache!
                cache.merge_query_stats(&resp.range_stats);
                rev_hit = resp.results.into_iter().next();
            }
        }
    }

    // 2. Optional IANA timezone (`tz.txg`)
    let mut tz_resp: Option<TxgTimezoneResponse> = None;
    if spec.timezone {
        let tz_path = spec.tz_path.as_deref().unwrap_or("tz.txg");
        let ts = spec.timestamp.unwrap_or(0);
        match step_timezone(tz_path, cache, lat, lon, ts)? {
            Step::NeedRanges(reqs) => push_unique(reqs),
            Step::Done(resp) => {
                cache.merge_query_stats(&resp.range_stats);
                tz_resp = Some(resp);
            }
        }
    }

    // 3. Optional arbitrary custom `TXGL` polygon layers — all missing ranges collected in parallel!
    let mut layer_results: BTreeMap<String, Vec<TxgLayerMatch>> = BTreeMap::new();
    for layer_path in &spec.layers {
        let mut layer_missing = Vec::new();
        match step_layer_lookup_inner(
            layer_path,
            cache,
            lat,
            lon,
            spec.include_geometry,
            16,
            &mut layer_missing,
        )? {
            None => push_unique(layer_missing),
            Some((name, _, matches)) => {
                let key = if name.is_empty() {
                    layer_path.clone()
                } else {
                    name
                };
                layer_results.insert(key, matches);
            }
        }
    }

    if !all_missing.is_empty() {
        return Ok(Step::NeedRanges(all_missing));
    }

    let spatial = if spec.spatial {
        encode_spatial(lat, lon)
    } else {
        None
    };

    Ok(Step::Done(TxgEnrichResponse {
        lat,
        lon,
        reverse: rev_hit,
        timezone: tz_resp,
        spatial,
        layers: layer_results,
        range_stats: cache.take_query_stats(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryRangeSource, run_sync};

    #[test]
    fn layer_txg_roundtrip_pip_holes_and_geojson_pack() {
        let tmp = std::env::temp_dir().join(format!(
            "texspace_layer_test_{}.geojson",
            std::process::id()
        ));
        let out = std::env::temp_dir().join(format!(
            "texspace_layer_test_{}.txg",
            std::process::id()
        ));
        // Outer square [-123,-121] x [37,39] with a hole [-122.2,-122.0] x [37.4,37.6],
        // plus an inner enclave zone inside [-122.5,-122.35] x [37.7,37.82].
        let gj = serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "properties": { "GEOID": "06075", "name": "Bay Area Outer", "zone": "B" },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [
                            [[-123.0, 37.0], [-121.0, 37.0], [-121.0, 39.0], [-123.0, 39.0], [-123.0, 37.0]],
                            [[-122.2, 37.4], [-122.0, 37.4], [-122.0, 37.6], [-122.2, 37.6], [-122.2, 37.4]]
                        ]
                    }
                },
                {
                    "type": "Feature",
                    "properties": { "GEOID": "SF-CORE", "name": "San Francisco Express", "sla_min": 30 },
                    "geometry": {
                        "type": "Polygon",
                        "coordinates": [
                            [[-122.5, 37.7], [-122.35, 37.7], [-122.35, 37.82], [-122.5, 37.82], [-122.5, 37.7]]
                        ]
                    }
                }
            ]
        });
        std::fs::write(&tmp, serde_json::to_string(&gj).unwrap()).unwrap();

        let stats = pack_geojson_to_layer_txg(
            &tmp,
            &out,
            "delivery_zones",
            "Test delivery zones",
            Some("GEOID"),
            None,
        )
        .unwrap();
        assert_eq!(stats.features, 2);

        let bytes = std::fs::read(&out).unwrap();
        let mut src = MemoryRangeSource::default();
        src.insert("layers/delivery_zones.txg", bytes);
        let mut cache = TxgCache::new();

        // Point inside both SF Core and Bay Area Outer -> smallest bbox matches first!
        let r1 = run_sync(&mut cache, &src, |c| {
            step_layer_lookup("layers/delivery_zones.txg", c, 37.75, -122.42, true, 10)
        })
        .unwrap();
        assert_eq!(r1.layer, "delivery_zones");
        assert_eq!(r1.count, 2);
        assert_eq!(r1.matches[0].id, "SF-CORE");
        assert_eq!(r1.matches[0].properties["sla_min"], 30);
        assert!(r1.matches[0].geometry.is_some());
        assert_eq!(r1.matches[1].id, "06075");

        // Point inside the hole -> 0 matches!
        let r_hole = run_sync(&mut cache, &src, |c| {
            step_layer_lookup("layers/delivery_zones.txg", c, 37.5, -122.1, false, 10)
        })
        .unwrap();
        assert_eq!(r_hole.count, 0);

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&out);
    }
}
