//! Sans-I/O HTTP-Range query engine for TXG v1 archives (`TXGR` router + `TXGS` shards).
//!
//! Uses a deterministic cache-driven replay model:
//! 1. Caller invokes `TxgEngine::step_*(&mut cache, ...)`
//! 2. Engine returns `Step::NeedRanges(reqs)` containing ALL missing byte ranges for the current
//!    stage so the caller can fetch them in **one parallel network RTT** (`Promise.all` in JS /
//!    HTTP keep-alive or local `pread` in Rust).
//! 3. Caller inserts fetched bytes into `TxgCache` and calls `step_*` again until `Step::Done(res)`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Result, bail};
use geo::{BoundingRect, Contains, Coord, Geometry, LineString, Point};
use s2rst::s2::CellId;
use serde::{Deserialize, Serialize};
use strsim::jaro_winkler;
use texspace_spatial::{Footprint, S2Footprint, cover_point, haversine_meters};
use texspace_text::{
    decode_full_plus_code, double_metaphone, extract_sub_premise, is_bare_street_affix,
    normalize_attribute, normalize_housenumber, parse_direct_coordinate, romanize_to_latin_variants,
    strip_directional_affix, tokenize,
};

use crate::codec::*;
use crate::format::*;

/// Layer constants matching `texspace_ingest::Layer` discriminants.
pub const LAYER_COUNTRY: u8 = 0;
pub const LAYER_REGION: u8 = 1;
pub const LAYER_COUNTY: u8 = 2;
pub const LAYER_LOCALITY: u8 = 3;
pub const LAYER_MACROHOOD: u8 = 4;
pub const LAYER_NEIGHBOURHOOD: u8 = 5;
pub const LAYER_MICROHOOD: u8 = 6;
pub const LAYER_POSTALCODE: u8 = 7;
pub const LAYER_CAMPUS: u8 = 8;
pub const LAYER_STREET: u8 = 9;
pub const LAYER_LANDMARK: u8 = 10;
pub const LAYER_VENUE: u8 = 11;
pub const LAYER_ADDRESS: u8 = 12;
pub const LAYER_PARCEL: u8 = 13;

pub fn layer_name(layer: u8) -> &'static str {
    match layer {
        0 => "country",
        1 => "region",
        2 => "county",
        3 => "locality",
        4 => "macrohood",
        5 => "neighbourhood",
        6 => "microhood",
        7 => "postalcode",
        8 => "campus",
        9 => "street",
        10 => "landmark",
        11 => "venue",
        12 => "address",
        13 => "parcel",
        _ => "venue",
    }
}

/// Initial speculative read size for a file's header + root block when `root_end` isn't known yet
/// (256 KiB comfortably covers the full 128-shard planet `router.txg` root in 1 single RTT).
pub const INITIAL_PROBE_BYTES: u32 = 262_144;
const POLYGON_BORDER_TOLERANCE_M: f64 = 120.0;

/// One HTTP `Range: bytes=offset..(offset + len - 1)` request emitted by the Sans-I/O engine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RangeReq {
    /// Archive path relative to base URL/directory (e.g. `"router.txg"` or `"shards/us_ca.txg"`).
    pub path: String,
    pub offset: u64,
    pub len: u32,
    /// When `true` (initial speculative `0..131072` probe), callers may return fewer bytes if EOF is reached.
    pub clamp_eof: bool,
}

/// Exact network/IO telemetry recorded for every query.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RangeStats {
    pub rtt_rounds: u32,
    pub range_requests: u32,
    pub cache_hits: u32,
    pub bytes_fetched: u64,
}

/// Outcome of one Sans-I/O engine step.
#[derive(Clone, Debug)]
pub enum Step<T> {
    NeedRanges(Vec<RangeReq>),
    Done(T),
}

/// Query options shared by search, verify, and autocomplete.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgQueryOptions {
    pub limit: usize,
    pub focus_lat: Option<f64>,
    pub focus_lon: Option<f64>,
}

/// A single geocoding hit returned by TXG search / autocomplete.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgHit {
    pub label: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    pub match_level: String,
    pub confidence: f64,
    pub score: f64,
    pub shard_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicting_tokens: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<TxgComponents>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgComponents {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbourhood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub county: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgSearchResponse {
    pub query: String,
    pub count: usize,
    pub results: Vec<TxgHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgReverseHit {
    pub label: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    pub match_level: String,
    pub distance_m: f64,
    pub confidence: f64,
    pub shard_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    pub components: TxgComponents,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgReverseResponse {
    pub lat: f64,
    pub lon: f64,
    pub count: usize,
    pub results: Vec<TxgReverseHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgVerifyResponse {
    pub query: String,
    pub verified: bool,
    pub deliverable: bool,
    pub status: String,
    pub precision: String,
    pub confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    pub components: TxgComponents,
    pub formatted_lines: Vec<String>,
    pub corrections: Vec<String>,
    pub conflicting_tokens: Vec<String>,
    pub alternatives: Vec<TxgHit>,
    pub range_stats: RangeStats,
}

// ---------------------------------------------------------------------------
// Persistent Block Cache (shared across queries in a session)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlockKey {
    path: String,
    offset: u64,
    len: u32,
}

/// Session-scoped immutable range & decoded-block cache.
#[derive(Default)]
pub struct TxgCache {
    /// Raw fetched bytes keyed by `(path, offset, len)`.
    raw_ranges: HashMap<BlockKey, Vec<u8>>,
    /// Decoded `router.txg` header + root, cached once per router path.
    routers: HashMap<String, (RouterHeader, RouterRoot)>,
    /// Decoded `<shard>.txg` header + root, cached once per shard path.
    shards: HashMap<String, (ShardHeader, ShardRoot)>,
    /// Decoded `router.txg` attr leaf blocks.
    router_attr_blocks: HashMap<BlockKey, Vec<AttrShardRow>>,
    /// Decoded `router.txg` admin leaf blocks.
    router_admin_blocks: HashMap<BlockKey, Vec<RouterAdminRow>>,
    /// Decoded shard `ATTR` leaf blocks.
    shard_attr_blocks: HashMap<BlockKey, Vec<AttrRow>>,
    /// Decoded shard `POST` spill blocks.
    shard_post_blocks: HashMap<BlockKey, Vec<(u64, u32)>>,
    /// Decoded shard `ENTS` blocks.
    shard_ent_blocks: HashMap<BlockKey, Vec<TxgEntity>>,
    /// Decoded shard `ADDR` blocks.
    shard_addr_blocks: HashMap<BlockKey, Vec<TxgAddr>>,
    /// Decoded shard `ADMIN` / `ADMIN_MACRO` blocks.
    shard_admin_blocks: HashMap<BlockKey, Vec<TxgAdmin>>,
    /// Current query's stats accumulator.
    cur_stats: RangeStats,
    /// Lifetime cache stats.
    pub total_bytes_fetched: u64,
    pub total_range_requests: u64,
    pub total_cache_hits: u64,
}

impl TxgCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_query(&mut self) {
        self.cur_stats = RangeStats::default();
    }

    pub fn take_query_stats(&mut self) -> RangeStats {
        std::mem::take(&mut self.cur_stats)
    }

    pub fn cached_block_count(&self) -> usize {
        self.raw_ranges.len()
    }

    /// Insert a single fetched range without bumping `rtt_rounds` (for WASM `Promise.all` loops;
    /// call `finish_round()` once after all ranges in the parallel batch have been inserted).
    pub fn insert_single_range(&mut self, req: RangeReq, bytes: Vec<u8>) {
        self.cur_stats.range_requests += 1;
        self.cur_stats.bytes_fetched += bytes.len() as u64;
        self.total_range_requests += 1;
        self.total_bytes_fetched += bytes.len() as u64;
        self.raw_ranges.insert(
            BlockKey {
                path: req.path,
                offset: req.offset,
                len: req.len,
            },
            bytes,
        );
    }

    /// Record completion of one parallel network RTT batch (used with `insert_single_range`).
    pub fn finish_round(&mut self) {
        self.cur_stats.rtt_rounds += 1;
    }

    /// Insert fetched response bytes for a batch of `RangeReq`s emitted by `Step::NeedRanges`.
    pub fn insert_ranges(&mut self, responses: Vec<(RangeReq, Vec<u8>)>) {
        if !responses.is_empty() {
            self.cur_stats.rtt_rounds += 1;
        }
        for (req, bytes) in responses {
            self.cur_stats.range_requests += 1;
            self.cur_stats.bytes_fetched += bytes.len() as u64;
            self.total_range_requests += 1;
            self.total_bytes_fetched += bytes.len() as u64;
            self.raw_ranges.insert(
                BlockKey {
                    path: req.path,
                    offset: req.offset,
                    len: req.len,
                },
                bytes,
            );
        }
    }

    fn fetch_raw<'a>(
        &'a mut self,
        path: &str,
        offset: u64,
        len: u32,
        clamp_eof: bool,
        missing: &mut Vec<RangeReq>,
    ) -> Option<&'a [u8]> {
        let key = BlockKey {
            path: path.to_string(),
            offset,
            len,
        };
        if self.raw_ranges.contains_key(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return self.raw_ranges.get(&key).map(|v| v.as_slice());
        }
        // Check if an initial `offset == 0` probe already covers `[offset .. offset + len]`.
        let probe_key = BlockKey {
            path: path.to_string(),
            offset: 0,
            len: INITIAL_PROBE_BYTES,
        };
        if let Some(buf) = self.raw_ranges.get(&probe_key) {
            let end = offset.saturating_add(len as u64) as usize;
            if end <= buf.len() {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                return Some(&buf[offset as usize..end]);
            }
        }
        let req = RangeReq {
            path: path.to_string(),
            offset,
            len,
            clamp_eof,
        };
        if !missing.contains(&req) {
            missing.push(req);
        }
        None
    }

    fn ensure_router(&mut self, path: &str, missing: &mut Vec<RangeReq>) -> Result<Option<RouterRoot>> {
        if let Some((_, root)) = self.routers.get(path) {
            return Ok(Some(root.clone()));
        }
        // First try speculative 0..INITIAL_PROBE_BYTES probe.
        let Some(head_buf) = self.fetch_raw(path, 0, INITIAL_PROBE_BYTES, true, missing) else {
            return Ok(None);
        };
        let head_owned = head_buf.to_vec();
        let hdr = RouterHeader::from_bytes(&head_owned)?;
        let root_end = (hdr.root_offset + hdr.root_comp_len) as usize;
        let root_comp: Vec<u8> = if root_end <= head_owned.len() {
            head_owned[hdr.root_offset as usize..root_end].to_vec()
        } else {
            let Some(full) = self.fetch_raw(
                path,
                hdr.root_offset,
                hdr.root_comp_len as u32,
                false,
                missing,
            ) else {
                return Ok(None);
            };
            full.to_vec()
        };
        let raw = decompress_block(&root_comp, hdr.compression, hdr.root_raw_len as usize)?;
        let root = RouterRoot::decode(&raw, hdr.compression, hdr.root_offset + hdr.root_comp_len)?;
        self.routers.insert(path.to_string(), (hdr, root.clone()));
        Ok(Some(root))
    }

    fn ensure_shard(
        &mut self,
        path: &str,
        root_hint_bytes: Option<u32>,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<ShardRoot>> {
        if let Some((_, root)) = self.shards.get(path) {
            return Ok(Some(root.clone()));
        }
        let probe_len = root_hint_bytes
            .filter(|&n| n >= HEADER_SIZE as u32)
            .unwrap_or(INITIAL_PROBE_BYTES);
        let clamp = root_hint_bytes.is_none();
        let Some(head_buf) = self.fetch_raw(path, 0, probe_len, clamp, missing) else {
            return Ok(None);
        };
        let head_owned = head_buf.to_vec();
        let hdr = ShardHeader::from_bytes(&head_owned)?;
        let root_end = (hdr.root_offset + hdr.root_comp_len) as usize;
        let root_comp: Vec<u8> = if root_end <= head_owned.len() {
            head_owned[hdr.root_offset as usize..root_end].to_vec()
        } else {
            let Some(full) = self.fetch_raw(
                path,
                hdr.root_offset,
                hdr.root_comp_len as u32,
                false,
                missing,
            ) else {
                return Ok(None);
            };
            full.to_vec()
        };
        let raw = decompress_block(&root_comp, hdr.compression, hdr.root_raw_len as usize)?;
        let root = ShardRoot::decode(&raw, hdr.compression, hdr.root_offset + hdr.root_comp_len)?;
        self.shards.insert(path.to_string(), (hdr, root.clone()));
        Ok(Some(root))
    }

    fn get_router_attr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<AttrShardRow>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.router_attr_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_attr_shard_block(&raw)?;
        self.router_attr_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_router_admin_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<RouterAdminRow>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.router_admin_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_router_admin_block(&raw)?;
        self.router_admin_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_shard_attr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<AttrRow>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_attr_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_attr_block(&raw)?;
        self.shard_attr_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_shard_post_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<(u64, u32)>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_post_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_post_block(&raw)?;
        self.shard_post_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_shard_ent_block(
        &mut self,
        path: &str,
        comp: Compression,
        ef: EntFence,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<TxgEntity>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: ef.block.offset,
            len: ef.block.comp_len,
        };
        if let Some(v) = self.shard_ent_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, ef.block.offset, ef.block.comp_len, false, missing)
        else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, ef.block.raw_len as usize)?;
        let rows = decode_ent_block(&raw, ef.first_hilbert_id)?;
        self.shard_ent_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_shard_addr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<TxgAddr>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_addr_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_addr_block(&raw)?;
        self.shard_addr_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    fn get_shard_admin_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<TxgAdmin>>> {
        if bref.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_admin_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = decode_admin_block(&raw)?;
        self.shard_admin_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }
}

// ---------------------------------------------------------------------------
// Engine Target Configuration
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum TxgTarget {
    /// Global multi-shard archive anchored at `router.txg` (e.g. `"router.txg"`).
    Routed { router_path: String },
    /// Standalone single shard (e.g. `"us_ca.txg"`).
    SingleShard { shard_path: String },
}

// ---------------------------------------------------------------------------
// Public Sans-I/O Entry Points
// ---------------------------------------------------------------------------

pub fn step_search(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    // Fast-path 1: direct coordinates or Plus Codes (0 Range requests!).
    if let Some((lat, lon)) = parse_direct_coordinate(trimmed)
        .map(|(la, lo, _)| (la, lo))
        .or_else(|| decode_full_plus_code(trimmed))
    {
        let hit = TxgHit {
            label: format!("{lat:.6}, {lon:.6}"),
            name: format!("{lat:.6}, {lon:.6}"),
            lat,
            lon,
            layer: "address".to_string(),
            match_level: "coordinate".to_string(),
            confidence: 0.99,
            score: 12.0,
            shard_id: "direct".to_string(),
            housenumber: None,
            unit: None,
            apn: None,
            postcode: None,
            highlights: Vec::new(),
            matched_tokens: vec![trimmed.to_string()],
            conflicting_tokens: Vec::new(),
            components: None,
        };
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 1,
            results: vec![hit],
            range_stats: cache.take_query_stats(),
        }));
    }

    // Extract unit/sub-premise & build candidate spans.
    let raw_tokens = tokenize(trimmed);
    let sub_premise = extract_sub_premise(trimmed, &raw_tokens);
    let unit_display = sub_premise.as_ref().map(|u| u.display.clone());
    let unit_mask = sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0);
    let tokens: Vec<String> = raw_tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| (*i >= 64) || (unit_mask & (1u64 << i)) == 0)
        .map(|(_, t)| t.clone())
        .collect();
    let tokens = if tokens.is_empty() { raw_tokens } else { tokens };
    if tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    // Detect house number (leading token, or trailing after a street token).
    let (housenumber, hn_idx) = detect_housenumber(&tokens);
    let spans = enumerate_query_spans(&tokens, hn_idx);

    // Stage 1: Resolve target shard(s).
    let mut missing: Vec<RangeReq> = Vec::new();
    let target_shards: Vec<(String, Option<u32>)> = match target {
        TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(routed) = route_query_shards(
                router_path,
                &router,
                cache,
                &spans,
                opts.focus_lat.zip(opts.focus_lon),
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            routed
        }
    };

    // Stage 2: Load shard root(s) in parallel.
    let mut roots: Vec<(String, ShardRoot)> = Vec::new();
    for (sp, hint) in &target_shards {
        if let Some(root) = cache.ensure_shard(sp, *hint, &mut missing)? {
            roots.push((sp.clone(), root));
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 3: Load all candidate `ATTR` leaf blocks + `ADMIN_MACRO` across selected shards in parallel!
    let mut shard_attr_hits: Vec<Vec<(SpanCandidate, AttrRow)>> = Vec::with_capacity(roots.len());
    let mut shard_macros: Vec<Vec<TxgAdmin>> = Vec::with_capacity(roots.len());
    for (sp, root) in &roots {
        let mut needed_fences: Vec<BlockRef> = Vec::new();
        for sc in &spans {
            if let Some(f) = find_str_fence(&root.attr_fences, &sc.norm) {
                if !needed_fences.contains(&f.block) {
                    needed_fences.push(f.block);
                }
            }
        }
        let mut block_map: HashMap<u64, Vec<AttrRow>> = HashMap::new();
        for bref in needed_fences {
            if let Some(rows) = cache.get_shard_attr_block(sp, root.compression, bref, &mut missing)?
            {
                block_map.insert(bref.offset, rows);
            }
        }
        let macros = cache
            .get_shard_admin_block(sp, root.compression, root.macro_admin_block, &mut missing)?
            .unwrap_or_default();
        shard_macros.push(macros);

        let mut matched_amrs: Vec<(SpanCandidate, AttrRow)> = Vec::new();
        if missing.is_empty() {
            for sc in &spans {
                if let Some(f) = find_str_fence(&root.attr_fences, &sc.norm) {
                    if let Some(rows) = block_map.get(&f.block.offset) {
                        if let Ok(idx) = rows.binary_search_by(|r| r.norm.as_str().cmp(&sc.norm)) {
                            matched_amrs.push((sc.clone(), rows[idx].clone()));
                        }
                    }
                }
            }
        }
        shard_attr_hits.push(matched_amrs);
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 4: Run TEXSPACE S2 CellUnion DFS per shard + load spilled `POST` chunks overlapping focus!
    let mut shard_plans: Vec<ShardInterpPlan> = Vec::with_capacity(roots.len());
    for (si, ((sp, root), amrs)) in roots.iter().zip(shard_attr_hits.iter()).enumerate() {
        let mut interps = run_texspace_dfs(amrs, 24);
        // Prune low-coverage tail interpretations so we never fetch dozens of irrelevant blocks!
        if let Some(best_cov) = interps.first().map(|i| i.mask.count_ones()) {
            let min_cov = if best_cov >= 2 { best_cov } else { 1 };
            interps.retain(|i| i.mask.count_ones() >= min_cov);
            interps.truncate(6);
        }
        let mut entity_ids: BTreeSet<u32> = BTreeSet::new();
        let mut interp_entities: Vec<(Interp, Vec<u32>)> = Vec::new();
        let mut rescue_s2_cells: Vec<u64> = Vec::new();

        for interp in &interps {
            let focus_ranges = footprint_to_ranges(&interp.focus);
            let mut per_amr_sets: Vec<BTreeSet<u32>> = Vec::new();
            let mut all_loaded = true;

            for &ai in &interp.amr_indices {
                let (_, row) = &amrs[ai];
                let mut hids: BTreeSet<u32> = BTreeSet::new();
                match &row.postings {
                    AttrPostings::Inline(pairs) => {
                        for &(c, hid) in pairs {
                            if cell_overlaps_ranges(c, &focus_ranges) {
                                hids.insert(hid);
                            }
                        }
                    }
                    AttrPostings::Spilled {
                        first_block,
                        block_count,
                    } => {
                        let start = *first_block as usize;
                        let end = (start + *block_count as usize).min(root.post_blocks.len());
                        let mut fetched_chunks = 0usize;
                        for pb in &root.post_blocks[start..end] {
                            if !block_overlaps_ranges(pb.first_s2_cell, pb.last_s2_cell, &focus_ranges)
                            {
                                continue;
                            }
                            fetched_chunks += 1;
                            if fetched_chunks > 4 {
                                break;
                            }
                            if let Some(pairs) =
                                cache.get_shard_post_block(sp, root.compression, pb.block, &mut missing)?
                            {
                                for (c, hid) in pairs {
                                    if cell_overlaps_ranges(c, &focus_ranges) {
                                        hids.insert(hid);
                                        if hids.len() >= 32 {
                                            break;
                                        }
                                    }
                                }
                            } else {
                                all_loaded = false;
                            }
                        }
                    }
                }
                per_amr_sets.push(hids);
            }

            if all_loaded {
                // Collect union of entities across matched spans in this spatial focus (deterministic!).
                let mut combined: Vec<u32> = Vec::new();
                for set in &per_amr_sets {
                    for &hid in set {
                        if combined.len() < 48 {
                            entity_ids.insert(hid);
                            combined.push(hid);
                        }
                    }
                }
                combined.sort_unstable();
                combined.dedup();
                interp_entities.push((interp.clone(), combined));
            }
        }

        // If house number is present and we have an admin focus with unmatched street tokens,
        // plan a local Hilbert `ENTS` scan inside the top focus (0 global trigrams!).
        if housenumber.is_some() {
            if let Some(top) = interps.first() {
                let unmatched_count = count_unmatched_tokens(&tokens, hn_idx, top.mask);
                if unmatched_count > 0 && top.focus.cells().len() <= 24 {
                    rescue_s2_cells = top.focus.cells().to_vec();
                }
            }
        }

        shard_plans.push(ShardInterpPlan {
            shard_idx: si,
            interp_entities,
            entity_ids: entity_ids.into_iter().collect(),
            rescue_s2_cells,
        });
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 5: Load all needed `ENTS` Hilbert blocks (including rescue neighborhood blocks) in parallel!
    let mut shard_entities: Vec<HashMap<u32, TxgEntity>> = Vec::with_capacity(roots.len());
    let mut shard_rescue_streets: Vec<Vec<TxgEntity>> = Vec::with_capacity(roots.len());
    for (plan, (sp, root)) in shard_plans.iter().zip(roots.iter()) {
        let mut needed_ent_fences: Vec<EntFence> = Vec::new();
        for &hid in &plan.entity_ids {
            if let Some(ef) = root.find_ent_block_by_id(hid) {
                if !needed_ent_fences.iter().any(|x| x.block.offset == ef.block.offset) {
                    needed_ent_fences.push(ef);
                }
            }
        }
        // Also collect local rescue `ENTS` blocks if a street typo needs local Hilbert rescue.
        let mut rescue_fences: Vec<EntFence> = Vec::new();
        for &cell in plan.rescue_s2_cells.iter().take(6) {
            let cid = CellId(cell);
            let rmin = cid.range_min().0;
            let rmax = cid.range_max().0;
            for ef in root.find_ent_blocks_for_s2_range(rmin, rmax, 3) {
                if rescue_fences.len() < 4
                    && !rescue_fences.iter().any(|x| x.block.offset == ef.block.offset)
                {
                    rescue_fences.push(ef);
                }
            }
        }
        for ef in &rescue_fences {
            if !needed_ent_fences.iter().any(|x| x.block.offset == ef.block.offset) {
                needed_ent_fences.push(*ef);
            }
        }

        let mut ent_map: HashMap<u32, TxgEntity> = HashMap::new();
        let mut rescue_streets: Vec<TxgEntity> = Vec::new();
        for ef in needed_ent_fences {
            let is_rescue = rescue_fences.iter().any(|x| x.block.offset == ef.block.offset);
            if let Some(ents) = cache.get_shard_ent_block(sp, root.compression, ef, &mut missing)? {
                for e in ents {
                    if is_rescue && e.layer == LAYER_STREET {
                        rescue_streets.push(e.clone());
                    }
                    if plan.entity_ids.binary_search(&e.hilbert_id).is_ok()
                        || plan.entity_ids.contains(&e.hilbert_id)
                    {
                        ent_map.insert(e.hilbert_id, e);
                    }
                }
            }
        }
        shard_entities.push(ent_map);
        shard_rescue_streets.push(rescue_streets);
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 6: Determine candidate street entities needing `ADDR` blocks + coordinates needing local `ADMIN` blocks!
    let mut addr_lookups: Vec<(usize, u32)> = Vec::new();
    let mut rescued_streets_by_shard: Vec<Vec<(TxgEntity, f64)>> = vec![Vec::new(); roots.len()];
    let hn_key_opt = housenumber.as_deref().map(hn_sort_key);

    for (si, plan) in shard_plans.iter().enumerate() {
        let ent_map = &shard_entities[si];
        let mut street_count = 0usize;
        for (_, hids) in &plan.interp_entities {
            for &hid in hids {
                if let Some(e) = ent_map.get(&hid) {
                    if e.layer == LAYER_STREET
                        && (e.flags & ENT_FLAG_HAS_ADDRS != 0)
                        && housenumber.is_some()
                        && !addr_lookups.contains(&(si, hid))
                        && street_count < 24
                    {
                        addr_lookups.push((si, hid));
                        street_count += 1;
                    }
                }
            }
        }

        // Local Hilbert fuzzy street rescue when exact street wasn't matched.
        if housenumber.is_some() && !shard_rescue_streets[si].is_empty() {
            let top_mask = plan
                .interp_entities
                .first()
                .map(|(i, _)| i.mask)
                .unwrap_or(0);
            let unmatched: Vec<String> = tokens
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != hn_idx && (top_mask & (1u64 << (*i).min(63))) == 0)
                .map(|(_, t)| t.clone())
                .collect();
            if !unmatched.is_empty() {
                let target_street = normalize_attribute(&unmatched.join(" "));
                let target_phon = double_metaphone(&target_street);
                let mut scored: Vec<(TxgEntity, f64)> = Vec::new();
                for st in &shard_rescue_streets[si] {
                    let sn = normalize_attribute(&st.name);
                    let sim = jaro_winkler(&target_street, &sn);
                    let phon_ok = !target_phon.0.is_empty() && double_metaphone(&sn).0 == target_phon.0;
                    let eff = if phon_ok { sim.max(0.86) } else { sim };
                    if eff >= 0.80 {
                        scored.push((st.clone(), eff));
                    }
                }
                scored.sort_by(|a, b| b.1.total_cmp(&a.1));
                scored.truncate(4);
                for (st, _) in &scored {
                    if st.flags & ENT_FLAG_HAS_ADDRS != 0 && !addr_lookups.contains(&(si, st.hilbert_id)) {
                        addr_lookups.push((si, st.hilbert_id));
                    }
                }
                rescued_streets_by_shard[si] = scored;
            }
        }
    }

    // Fetch `ADDR` blocks + local `ADMIN` blocks for top candidate coordinates in parallel!
    let mut addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>> = HashMap::new();
    for &(si, street_hid) in &addr_lookups {
        let (sp, root) = &roots[si];
        let fences = root.find_addr_blocks(street_hid, hn_key_opt, 2);
        let mut street_addrs: Vec<TxgAddr> = Vec::new();
        for af in fences {
            if let Some(rows) = cache.get_shard_addr_block(sp, root.compression, af.block, &mut missing)? {
                for a in rows {
                    if a.street_hilbert_id == street_hid {
                        street_addrs.push(a);
                    }
                }
            }
        }
        addr_by_street.insert((si, street_hid), street_addrs);
    }

    // Collect local ADMIN blocks deterministically around the top interpretation entities!
    let mut admin_locals_by_shard: Vec<Vec<TxgAdmin>> = vec![Vec::new(); roots.len()];
    for (si, (sp, root)) in roots.iter().enumerate() {
        let mut probe_points: Vec<(f64, f64)> = Vec::new();
        for (_, hids) in &shard_plans[si].interp_entities {
            for &hid in hids {
                if let Some(e) = shard_entities[si].get(&hid) {
                    if !probe_points
                        .iter()
                        .any(|&(la, lo)| haversine_meters(la, lo, e.lat, e.lon) < 3_000.0)
                    {
                        probe_points.push((e.lat, e.lon));
                    }
                    if probe_points.len() >= 3 {
                        break;
                    }
                }
            }
            if probe_points.len() >= 3 {
                break;
            }
        }
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        for (la, lo) in probe_points {
            let fp = cover_point(la, lo, 2_000.0, 4);
            for &c in fp.cells() {
                let cid = CellId(c);
                for af in root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1) {
                    if admin_fences.len() < 3
                        && !admin_fences.iter().any(|x| x.block.offset == af.block.offset)
                    {
                        admin_fences.push(af);
                    }
                }
            }
        }
        for af in admin_fences {
            if let Some(rows) = cache.get_shard_admin_block(sp, root.compression, af.block, &mut missing)? {
                admin_locals_by_shard[si].extend(rows);
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 7: Score, resolve rooftops/parcels/interpolations, enrich labels, and rank!
    let meaningful_count = tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != hn_idx)
        .count()
        .max(1) as f64;
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let mut candidates: Vec<TxgHit> = Vec::new();

    for (si, plan) in shard_plans.iter().enumerate() {
        let (_, root) = &roots[si];
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let macros = &shard_macros[si];
        let locals = &admin_locals_by_shard[si];

        for (interp, hids) in &plan.interp_entities {
            let mut matched_ents: Vec<&TxgEntity> = hids
                .iter()
                .filter_map(|hid| ent_map.get(hid))
                .collect();
            if matched_ents.is_empty() {
                continue;
            }
            matched_ents.sort_by(|a, b| {
                layer_specificity_rank(b.layer)
                    .cmp(&layer_specificity_rank(a.layer))
                    .then_with(|| b.pop_q8.cmp(&a.pop_q8))
            });

            let matched_toks: Vec<String> = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].1.norm.clone())
                .collect();
            let conflicting_toks: Vec<String> = tokens
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != hn_idx && (interp.mask & (1u64 << (*i).min(63))) == 0)
                .map(|(_, t)| t.clone())
                .collect();
            let covered = (interp.mask.count_ones() as f64).min(meaningful_count);
            let coverage = covered / meaningful_count;
            let compactness = (1.0 / interp.focus_area_sr.max(1e-11).sqrt()).ln().clamp(0.0, 12.0) / 12.0;

            // Prefer street entities when house number is present, otherwise highest-specificity entity.
            let streets: Vec<&TxgEntity> = matched_ents
                .iter()
                .copied()
                .filter(|e| e.layer == LAYER_STREET)
                .collect();

            if let (Some(hn), false) = (housenumber.as_deref(), streets.is_empty()) {
                for st in streets.iter().take(6) {
                    let addrs = addr_by_street
                        .get(&(si, st.hilbert_id))
                        .map(|v| v.as_slice())
                        .unwrap_or(&[]);
                    let resolved = resolve_house_on_street(st, hn, addrs);
                    let (lat, lon, match_level, layer_str, apn, addr_pc, addr_boost) = match resolved {
                        Some(HouseHit::Parcel(a)) => (
                            a.lat,
                            a.lon,
                            "parcel",
                            "parcel",
                            if a.apn.is_empty() { None } else { Some(a.apn.clone()) },
                            if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                            3.6,
                        ),
                        Some(HouseHit::Rooftop(a)) => (
                            a.lat,
                            a.lon,
                            "rooftop",
                            "address",
                            None,
                            if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                            3.2,
                        ),
                        Some(HouseHit::Interpolated { lat, lon, postcode }) => (
                            lat,
                            lon,
                            "interpolated",
                            "address",
                            None,
                            postcode,
                            2.1,
                        ),
                        None => (st.lat, st.lon, "street", "street", None, None, 0.5),
                    };

                    let mut comps = resolve_txg_admin_hierarchy(macros, locals, lat, lon);
                    if comps.postcode.is_none() {
                        comps.postcode = addr_pc.clone();
                    }
                    // Reward rooftops whose resolved polygon hierarchy agrees with query admin tokens
                    // (e.g. `Friedrichstraße 43, Berlin` inside Berlin's Region polygon vs Brandenburg).
                    let admin_agree_bonus: f64 = matched_ents
                        .iter()
                        .filter(|e| matches!(e.layer, LAYER_COUNTRY..=LAYER_LOCALITY | LAYER_POSTALCODE))
                        .map(|e| {
                            let en = normalize_attribute(&e.name);
                            let agrees = [
                                comps.locality.as_deref(),
                                comps.county.as_deref(),
                                comps.region.as_deref(),
                                comps.postcode.as_deref(),
                                comps.country.as_deref(),
                            ]
                            .into_iter()
                            .flatten()
                            .any(|v| normalize_attribute(v) == en);
                            if agrees { 1.2 } else { 0.0 }
                        })
                        .sum::<f64>()
                        .min(2.4);
                    // Also use matched admin entities from the query itself if local admin blocks didn't cover it.
                    enrich_components_from_matched(&mut comps, &matched_ents);
                    comps.housenumber = Some(hn.to_string());
                    comps.street = Some(st.name.clone());
                    comps.unit = unit_display.clone();

                    let name = format!("{hn} {}", st.name);
                    let label = format_address_label(&name, &comps);
                    let focus_bias = focus_proximity_bias(focus_pt, lat, lon);
                    let score = coverage * 5.2
                        + (interp.idf_sum / 14.0).min(2.5)
                        + compactness * 0.6
                        + st.popularity() * 0.6
                        + addr_boost
                        + admin_agree_bonus
                        + focus_bias
                        - (conflicting_toks.len() as f64) * 0.45;
                    let conf = (score / 11.2).clamp(0.15, 0.99);

                    candidates.push(TxgHit {
                        label,
                        name,
                        lat,
                        lon,
                        layer: layer_str.to_string(),
                        match_level: match_level.to_string(),
                        confidence: (conf * 1000.0).round() / 1000.0,
                        score: (score * 1000.0).round() / 1000.0,
                        shard_id: root.shard_id.clone(),
                        housenumber: Some(hn.to_string()),
                        unit: unit_display.clone(),
                        apn,
                        postcode: comps.postcode.clone(),
                        highlights: Vec::new(),
                        matched_tokens: matched_toks.clone(),
                        conflicting_tokens: conflicting_toks.clone(),
                        components: Some(comps),
                    });
                }
            } else {
                let primary = matched_ents[0];
                let mut comps = resolve_txg_admin_hierarchy(macros, locals, primary.lat, primary.lon);
                enrich_components_from_matched(&mut comps, &matched_ents);
                if primary.layer == LAYER_STREET {
                    comps.street = Some(primary.name.clone());
                } else if primary.layer == LAYER_LOCALITY && comps.locality.is_none() {
                    comps.locality = Some(primary.name.clone());
                } else if primary.layer == LAYER_POSTALCODE && comps.postcode.is_none() {
                    comps.postcode = Some(primary.name.clone());
                }
                let label = format_address_label(&primary.name, &comps);
                let focus_bias = focus_proximity_bias(focus_pt, primary.lat, primary.lon);
                let spec_bonus = (layer_specificity_rank(primary.layer) as f64) * 0.12;
                let score = coverage * 5.2
                    + (interp.idf_sum / 14.0).min(2.5)
                    + compactness * 0.5
                    + primary.popularity() * 1.1
                    + spec_bonus
                    + focus_bias
                    - (conflicting_toks.len() as f64) * 0.45;
                let conf = (score / 10.5).clamp(0.12, 0.96);
                candidates.push(TxgHit {
                    label,
                    name: primary.name.clone(),
                    lat: primary.lat,
                    lon: primary.lon,
                    layer: layer_name(primary.layer).to_string(),
                    match_level: layer_name(primary.layer).to_string(),
                    confidence: (conf * 1000.0).round() / 1000.0,
                    score: (score * 1000.0).round() / 1000.0,
                    shard_id: root.shard_id.clone(),
                    housenumber: None,
                    unit: unit_display.clone(),
                    apn: None,
                    postcode: comps.postcode.clone(),
                    highlights: Vec::new(),
                    matched_tokens: matched_toks,
                    conflicting_tokens: conflicting_toks,
                    components: Some(comps),
                });
            }
        }

        // Also add any locally rescued fuzzy street hits!
        if let Some(hn) = housenumber.as_deref() {
            for (st, sim) in &rescued_streets_by_shard[si] {
                let addrs = addr_by_street
                    .get(&(si, st.hilbert_id))
                    .map(|v| v.as_slice())
                    .unwrap_or(&[]);
                let resolved = resolve_house_on_street(st, hn, addrs);
                let (lat, lon, match_level, layer_str, apn, addr_pc, addr_boost) = match resolved {
                    Some(HouseHit::Parcel(a)) => (
                        a.lat,
                        a.lon,
                        "parcel",
                        "parcel",
                        if a.apn.is_empty() { None } else { Some(a.apn.clone()) },
                        if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                        3.0,
                    ),
                    Some(HouseHit::Rooftop(a)) => (
                        a.lat,
                        a.lon,
                        "rooftop",
                        "address",
                        None,
                        if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                        2.6,
                    ),
                    Some(HouseHit::Interpolated { lat, lon, postcode }) => {
                        (lat, lon, "interpolated", "address", None, postcode, 1.8)
                    }
                    None => (st.lat, st.lon, "street", "street", None, None, 0.4),
                };
                let mut comps = resolve_txg_admin_hierarchy(macros, locals, lat, lon);
                if comps.postcode.is_none() {
                    comps.postcode = addr_pc;
                }
                comps.housenumber = Some(hn.to_string());
                comps.street = Some(st.name.clone());
                comps.unit = unit_display.clone();
                let name = format!("{hn} {}", st.name);
                let label = format_address_label(&name, &comps);
                let score = 4.6 + sim * 2.5 + addr_boost + focus_proximity_bias(focus_pt, lat, lon);
                let conf = (score / 11.2).clamp(0.35, 0.95);
                candidates.push(TxgHit {
                    label,
                    name,
                    lat,
                    lon,
                    layer: layer_str.to_string(),
                    match_level: match_level.to_string(),
                    confidence: (conf * 1000.0).round() / 1000.0,
                    score: (score * 1000.0).round() / 1000.0,
                    shard_id: root.shard_id.clone(),
                    housenumber: Some(hn.to_string()),
                    unit: unit_display.clone(),
                    apn,
                    postcode: comps.postcode.clone(),
                    highlights: Vec::new(),
                    matched_tokens: vec![normalize_attribute(&st.name)],
                    conflicting_tokens: Vec::new(),
                    components: Some(comps),
                });
            }
        }
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut results: Vec<TxgHit> = Vec::with_capacity(limit);
    for c in candidates {
        let dup = results.iter().any(|e| {
            e.name.eq_ignore_ascii_case(&c.name) && haversine_meters(e.lat, e.lon, c.lat, c.lon) < 150.0
        });
        if !dup {
            results.push(c);
            if results.len() >= limit {
                break;
            }
        }
    }

    Ok(Step::Done(TxgSearchResponse {
        query: query.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

pub fn step_verify(
    target: &TxgTarget,
    cache: &mut TxgCache,
    query: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgVerifyResponse>> {
    let mut s_opts = opts.clone();
    s_opts.limit = s_opts.limit.max(5);
    let resp = match step_search(target, cache, query, &s_opts)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(r) => r,
    };
    let Some(top) = resp.results.first() else {
        return Ok(Step::Done(TxgVerifyResponse {
            query: query.to_string(),
            verified: false,
            deliverable: false,
            status: "unverified".to_string(),
            precision: "none".to_string(),
            confidence: 0.0,
            label: None,
            lat: None,
            lon: None,
            apn: None,
            components: TxgComponents::default(),
            formatted_lines: Vec::new(),
            corrections: Vec::new(),
            conflicting_tokens: Vec::new(),
            alternatives: Vec::new(),
            range_stats: resp.range_stats,
        }));
    };

    let (status, deliverable) = match top.match_level.as_str() {
        "parcel" => ("verified_parcel", true),
        "rooftop" => ("verified_rooftop", true),
        "interpolated" => ("verified_interpolated", true),
        "street" => ("street_only", false),
        "postalcode" => ("postcode_only", false),
        "locality" | "macrohood" | "neighbourhood" => ("locality_only", false),
        _ => ("unverified", false),
    };
    let comps = top.components.clone().unwrap_or_default();
    let mut corrections: Vec<String> = Vec::new();
    if top.unit.is_some() {
        corrections.push("extracted_unit".to_string());
    }
    if !top.conflicting_tokens.is_empty() {
        corrections.push("ignored_conflicting_tokens".to_string());
        if let Some(ref loc) = comps.locality {
            if !query.to_lowercase().contains(&loc.to_lowercase()) {
                corrections.push("corrected_city".to_string());
            }
        }
    }
    let formatted_lines = format_postal_lines(&comps, &top.name);

    Ok(Step::Done(TxgVerifyResponse {
        query: query.to_string(),
        verified: deliverable && top.confidence >= 0.60,
        deliverable,
        status: status.to_string(),
        precision: top.match_level.clone(),
        confidence: top.confidence,
        label: Some(top.label.clone()),
        lat: Some(top.lat),
        lon: Some(top.lon),
        apn: top.apn.clone(),
        components: comps,
        formatted_lines,
        corrections,
        conflicting_tokens: top.conflicting_tokens.clone(),
        alternatives: resp.results.into_iter().skip(1).collect(),
        range_stats: resp.range_stats,
    }))
}

pub fn step_reverse(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: f64,
    lon: f64,
    limit: usize,
) -> Result<Step<TxgReverseResponse>> {
    let limit = if limit == 0 { 5 } else { limit };
    let mut missing: Vec<RangeReq> = Vec::new();

    // Stage 1: Pick enclosing shard from router catalog (0 extra RTTs once router root cached!).
    let (shard_path, root_hint) = match target {
        TxgTarget::SingleShard { shard_path } => (shard_path.clone(), None),
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(sd) = pick_shard_for_point(&router.shards, lat, lon) else {
                return Ok(Step::Done(TxgReverseResponse {
                    lat,
                    lon,
                    count: 0,
                    results: Vec::new(),
                    range_stats: cache.take_query_stats(),
                }));
            };
            (sd.rel_path.clone(), Some(sd.shard_root_end))
        }
    };

    // Stage 2: Load shard root.
    let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
        return Ok(Step::NeedRanges(missing));
    };

    // Stage 3: Compute S2 cap covering around `(lat, lon)` -> fetch ENTS + ADMIN_MACRO + ADMIN in 1 parallel RTT!
    let ent_cap = cover_point(lat, lon, 600.0, 8);
    let mut ent_fences: Vec<EntFence> = Vec::new();
    for &c in ent_cap.cells() {
        let cid = CellId(c);
        for ef in root.find_ent_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2) {
            if ent_fences.len() < 4 && !ent_fences.iter().any(|x| x.block.offset == ef.block.offset) {
                ent_fences.push(ef);
            }
        }
    }
    let admin_cap = cover_point(lat, lon, 6_000.0, 8);
    let mut admin_fences: Vec<AdminFence> = Vec::new();
    for &c in admin_cap.cells() {
        let cid = CellId(c);
        for af in root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 2) {
            if admin_fences.len() < 4 && !admin_fences.iter().any(|x| x.block.offset == af.block.offset)
            {
                admin_fences.push(af);
            }
        }
    }

    let mut nearby_ents: Vec<TxgEntity> = Vec::new();
    for ef in ent_fences {
        if let Some(rows) = cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
        {
            nearby_ents.extend(rows);
        }
    }
    let macros = cache
        .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
        .unwrap_or_default();
    let mut locals: Vec<TxgAdmin> = Vec::new();
    for af in admin_fences {
        if let Some(rows) = cache.get_shard_admin_block(&shard_path, root.compression, af.block, &mut missing)?
        {
            locals.extend(rows);
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Rank closest streets & POIs.
    let mut streets: Vec<(&TxgEntity, f64)> = nearby_ents
        .iter()
        .filter(|e| e.layer == LAYER_STREET)
        .map(|e| (e, entity_dist_m(lat, lon, e)))
        .filter(|&(_, d)| d <= 1_500.0)
        .collect();
    streets.sort_by(|a, b| a.1.total_cmp(&b.1));
    streets.truncate(8);

    // Stage 4: Fetch ADDR blocks for the top 4 closest streets with addresses in parallel!
    let mut addr_hits: Vec<(f64, &TxgEntity, TxgAddr)> = Vec::new();
    for &(st, _) in streets.iter().take(4) {
        if st.flags & ENT_FLAG_HAS_ADDRS == 0 {
            continue;
        }
        let fences = root.find_addr_blocks(st.hilbert_id, None, 8);
        for af in fences {
            if let Some(rows) = cache.get_shard_addr_block(&shard_path, root.compression, af.block, &mut missing)?
            {
                for a in rows {
                    if a.street_hilbert_id == st.hilbert_id {
                        let d = haversine_meters(lat, lon, a.lat, a.lon);
                        if d <= 250.0 {
                            addr_hits.push((d, st, a));
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let base_comps = resolve_txg_admin_hierarchy(&macros, &locals, lat, lon);
    let mut candidates: Vec<(u8, f64, TxgReverseHit)> = Vec::new();

    addr_hits.sort_by(|a, b| a.0.total_cmp(&b.0));
    for (d, st, a) in addr_hits.into_iter().take(limit * 2) {
        let mut c = base_comps.clone();
        if !a.postcode.is_empty() {
            c.postcode = Some(a.postcode.clone());
        }
        c.housenumber = Some(a.housenumber.clone());
        c.street = Some(st.name.clone());
        let name = format!("{} {}", a.housenumber, st.name);
        let label = format_address_label(&name, &c);
        let tier = if a.is_parcel && d <= 25.0 {
            0
        } else if d <= 60.0 {
            1
        } else {
            3
        };
        let conf = (0.98 - d / 400.0).clamp(0.55, 0.99);
        candidates.push((
            tier,
            d,
            TxgReverseHit {
                label,
                name,
                lat: a.lat,
                lon: a.lon,
                layer: if a.is_parcel { "parcel" } else { "address" }.to_string(),
                match_level: if a.is_parcel { "parcel" } else { "rooftop" }.to_string(),
                distance_m: (d * 10.0).round() / 10.0,
                confidence: (conf * 1000.0).round() / 1000.0,
                shard_id: root.shard_id.clone(),
                housenumber: Some(a.housenumber),
                apn: if a.apn.is_empty() { None } else { Some(a.apn) },
                components: c,
            },
        ));
    }

    // Nearby POIs (`<= 120 m`).
    for poi in nearby_ents
        .iter()
        .filter(|e| matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE))
    {
        let d = haversine_meters(lat, lon, poi.lat, poi.lon);
        if d <= 120.0 {
            let label = format_address_label(&poi.name, &base_comps);
            let tier = if d <= 35.0 { 1 } else { 2 };
            let conf = (0.90 - d / 300.0).clamp(0.50, 0.90);
            candidates.push((
                tier,
                d,
                TxgReverseHit {
                    label,
                    name: poi.name.clone(),
                    lat: poi.lat,
                    lon: poi.lon,
                    layer: layer_name(poi.layer).to_string(),
                    match_level: "poi".to_string(),
                    distance_m: (d * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    shard_id: root.shard_id.clone(),
                    housenumber: None,
                    apn: None,
                    components: base_comps.clone(),
                },
            ));
        }
    }

    // Closest street fallback.
    for &(st, d) in streets.iter().take(2) {
        let mut c = base_comps.clone();
        c.street = Some(st.name.clone());
        let label = format_address_label(&st.name, &c);
        candidates.push((
            4,
            d,
            TxgReverseHit {
                label,
                name: st.name.clone(),
                lat: st.lat,
                lon: st.lon,
                layer: "street".to_string(),
                match_level: "street".to_string(),
                distance_m: (d * 10.0).round() / 10.0,
                confidence: (0.82 - d / 1500.0).clamp(0.35, 0.82),
                shard_id: root.shard_id.clone(),
                housenumber: None,
                apn: None,
                components: c,
            },
        ));
    }

    // Admin fallback if nothing else matched.
    if candidates.is_empty() {
        if let Some(loc) = base_comps
            .locality
            .clone()
            .or_else(|| base_comps.region.clone())
            .or_else(|| base_comps.country.clone())
        {
            let label = format_address_label(&loc, &base_comps);
            candidates.push((
                5,
                0.0,
                TxgReverseHit {
                    label,
                    name: loc,
                    lat,
                    lon,
                    layer: "locality".to_string(),
                    match_level: "locality".to_string(),
                    distance_m: 0.0,
                    confidence: 0.55,
                    shard_id: root.shard_id.clone(),
                    housenumber: None,
                    apn: None,
                    components: base_comps,
                },
            ));
        }
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let mut results = Vec::with_capacity(limit);
    for (_, _, hit) in candidates {
        let dup = results.iter().any(|e: &TxgReverseHit| {
            e.name.eq_ignore_ascii_case(&hit.name) && haversine_meters(e.lat, e.lon, hit.lat, hit.lon) < 40.0
        });
        if !dup {
            results.push(hit);
            if results.len() >= limit {
                break;
            }
        }
    }

    Ok(Step::Done(TxgReverseResponse {
        lat,
        lon,
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

pub fn step_autocomplete(
    target: &TxgTarget,
    cache: &mut TxgCache,
    prefix: &str,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgSearchResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let trimmed = prefix.trim();
    let tokens = tokenize(trimmed);
    if tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    let leading_hn = tokens
        .first()
        .filter(|t| t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty() && t.len() <= 6)
        .map(|t| normalize_housenumber(t));
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let mut missing: Vec<RangeReq> = Vec::new();

    // Case 1: Global place prefix in routed mode (no leading house number -> 1 RTT via router admin blocks!).
    if leading_hn.is_none() {
        if let TxgTarget::Routed { router_path } = target {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let norm_pref = normalize_attribute(trimmed);
            let fences = router.find_admin_prefix_blocks(&norm_pref, 2);
            let mut admin_hits: Vec<RouterAdminRow> = Vec::new();
            for f in fences {
                if let Some(rows) =
                    cache.get_router_admin_block(router_path, router.compression, f.block, &mut missing)?
                {
                    for r in rows {
                        if r.name_norm.starts_with(&norm_pref) {
                            admin_hits.push(r);
                        }
                    }
                }
            }
            if !missing.is_empty() {
                return Ok(Step::NeedRanges(missing));
            }
            if !admin_hits.is_empty() {
                let mut results: Vec<TxgHit> = admin_hits
                    .into_iter()
                    .map(|r| {
                        let pop = (r.pop_q8 as f64) / 255.0;
                        let score = 4.0 + pop * 3.0 + focus_proximity_bias(focus_pt, r.lat, r.lon);
                        let shard_id = router
                            .shards
                            .get(r.shard_idx as usize)
                            .map(|s| s.shard_id.clone())
                            .unwrap_or_default();
                        let hl = compute_highlights(&r.display_name, trimmed);
                        TxgHit {
                            label: r.display_name.clone(),
                            name: r.display_name,
                            lat: r.lat,
                            lon: r.lon,
                            layer: layer_name(r.layer).to_string(),
                            match_level: layer_name(r.layer).to_string(),
                            confidence: (score / 8.5).clamp(0.30, 0.96),
                            score,
                            shard_id,
                            housenumber: None,
                            unit: None,
                            apn: None,
                            postcode: None,
                            highlights: hl,
                            matched_tokens: vec![norm_pref.clone()],
                            conflicting_tokens: Vec::new(),
                            components: None,
                        }
                    })
                    .collect();
                results.sort_by(|a, b| b.score.total_cmp(&a.score));
                results.truncate(limit);
                return Ok(Step::Done(TxgSearchResponse {
                    query: prefix.to_string(),
                    count: results.len(),
                    results,
                    range_stats: cache.take_query_stats(),
                }));
            }
        }
    }

    // Case 2: Street/address prefix inside focused or routed shard!
    let (street_prefix, ctx_prefix) = if leading_hn.is_some() && tokens.len() >= 2 {
        split_street_and_ctx(&tokens[1..])
    } else {
        (normalize_attribute(trimmed), None)
    };
    if street_prefix.len() < 2 {
        return Ok(Step::Done(TxgSearchResponse {
            query: prefix.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    let (shard_path, root_hint) = match target {
        TxgTarget::SingleShard { shard_path } => (shard_path.clone(), None),
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            if let Some((fla, flo)) = focus_pt {
                if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                    (sd.rel_path.clone(), Some(sd.shard_root_end))
                } else {
                    return Ok(Step::Done(TxgSearchResponse {
                        query: prefix.to_string(),
                        count: 0,
                        results: Vec::new(),
                        range_stats: cache.take_query_stats(),
                    }));
                }
            } else {
                // Route via prefix lookup in `router.txg`.
                let mut bm = 0u128;
                for f in find_str_prefix_fences(&router.attr_fences, &street_prefix, 2) {
                    if let Some(rows) =
                        cache.get_router_attr_block(router_path, router.compression, f.block, &mut missing)?
                    {
                        for r in rows {
                            if r.attr_norm.starts_with(&street_prefix) {
                                bm |= r.shard_mask;
                            }
                        }
                    }
                }
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
                let bit = if bm != 0 { bm.trailing_zeros() as usize } else { 0 };
                let Some(sd) = router.shards.get(bit) else {
                    return Ok(Step::Done(TxgSearchResponse {
                        query: prefix.to_string(),
                        count: 0,
                        results: Vec::new(),
                        range_stats: cache.take_query_stats(),
                    }));
                };
                (sd.rel_path.clone(), Some(sd.shard_root_end))
            }
        }
    };

    let Some(root) = cache.ensure_shard(&shard_path, root_hint, &mut missing)? else {
        return Ok(Step::NeedRanges(missing));
    };

    // Fetch matching `ATTR` prefix block(s) + `ADMIN_MACRO` in parallel.
    let attr_fences = find_str_prefix_fences(&root.attr_fences, &street_prefix, 4);
    let focus_fp = focus_pt.map(|(la, lo)| cover_point(la, lo, 30_000.0, 12));
    let mut matching_attrs: Vec<AttrRow> = Vec::new();
    for f in attr_fences {
        if let Some(rows) = cache.get_shard_attr_block(&shard_path, root.compression, f.block, &mut missing)?
        {
            for r in rows {
                if r.norm.starts_with(&street_prefix) {
                    if let Some(ref ffp) = focus_fp
                        && !r.footprint.overlaps(ffp)
                    {
                        continue;
                    }
                    matching_attrs.push(r);
                }
            }
        }
    }
    matching_attrs.sort_by(|a, b| {
        a.norm
            .len()
            .cmp(&b.norm.len())
            .then_with(|| b.entity_count.cmp(&a.entity_count))
    });
    matching_attrs.truncate(16);
    let macros = cache
        .get_shard_admin_block(&shard_path, root.compression, root.macro_admin_block, &mut missing)?
        .unwrap_or_default();
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Gather entity IDs from matched prefix attributes (preferring ones near `focus_pt`).
    let focus_ranges = focus_fp.as_ref().map(footprint_to_ranges);
    let mut cand_hids: Vec<u32> = Vec::new();
    for a in &matching_attrs {
        match &a.postings {
            AttrPostings::Inline(pairs) => {
                for &(c, hid) in pairs {
                    if focus_ranges.as_ref().is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                        cand_hids.push(hid);
                    }
                }
            }
            AttrPostings::Spilled {
                first_block,
                block_count,
            } => {
                let start = *first_block as usize;
                let end = (start + *block_count as usize).min(root.post_blocks.len());
                let mut chunks = 0usize;
                for pb in &root.post_blocks[start..end] {
                    if let Some(ref fr) = focus_ranges {
                        if !block_overlaps_ranges(pb.first_s2_cell, pb.last_s2_cell, fr) {
                            continue;
                        }
                    }
                    chunks += 1;
                    if chunks > 2 {
                        break;
                    }
                    if let Some(pairs) =
                        cache.get_shard_post_block(&shard_path, root.compression, pb.block, &mut missing)?
                    {
                        for (c, hid) in pairs {
                            if focus_ranges.as_ref().is_none_or(|fr| cell_overlaps_ranges(c, fr)) {
                                cand_hids.push(hid);
                                if cand_hids.len() >= 48 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }
    cand_hids.sort_unstable();
    cand_hids.dedup();
    cand_hids.truncate(32);

    // Fetch `ENTS` blocks.
    let mut ents: Vec<TxgEntity> = Vec::new();
    let mut seen_ent_blocks: HashSet<u64> = HashSet::new();
    for &hid in &cand_hids {
        if let Some(ef) = root.find_ent_block_by_id(hid) {
            if seen_ent_blocks.insert(ef.block.offset) {
                if let Some(rows) = cache.get_shard_ent_block(&shard_path, root.compression, ef, &mut missing)?
                {
                    for e in rows {
                        if cand_hids.binary_search(&e.hilbert_id).is_ok() {
                            ents.push(e);
                        }
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Sort by focus proximity + popularity, then fetch ADDR + local ADMIN for top hits.
    ents.sort_by(|a, b| {
        let sa = a.popularity() + focus_proximity_bias(focus_pt, a.lat, a.lon);
        let sb = b.popularity() + focus_proximity_bias(focus_pt, b.lat, b.lon);
        sb.total_cmp(&sa)
    });
    ents.truncate(10);

    let hn_key_opt = leading_hn.as_deref().map(hn_sort_key);
    let mut addr_map: HashMap<u32, Vec<TxgAddr>> = HashMap::new();
    let mut locals: Vec<TxgAdmin> = Vec::new();
    let mut seen_admin_blocks: HashSet<u64> = HashSet::new();

    for e in &ents {
        if let (Some(_), true) = (&leading_hn, e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0)) {
            let mut rows_out = Vec::new();
            for af in root.find_addr_blocks(e.hilbert_id, hn_key_opt, 2) {
                if let Some(rows) =
                    cache.get_shard_addr_block(&shard_path, root.compression, af.block, &mut missing)?
                {
                    for a in rows {
                        if a.street_hilbert_id == e.hilbert_id {
                            rows_out.push(a);
                        }
                    }
                }
            }
            addr_map.insert(e.hilbert_id, rows_out);
        }
        let fp = cover_point(e.lat, e.lon, 3_000.0, 4);
        for &c in fp.cells() {
            let cid = CellId(c);
            for af in root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1) {
                if seen_admin_blocks.len() < 4 && seen_admin_blocks.insert(af.block.offset) {
                    if let Some(rows) =
                        cache.get_shard_admin_block(&shard_path, root.compression, af.block, &mut missing)?
                    {
                        locals.extend(rows);
                    }
                }
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let mut results: Vec<TxgHit> = Vec::new();
    for e in &ents {
        if let Some(ref hn) = leading_hn {
            if e.layer != LAYER_STREET {
                continue;
            }
            let addrs = addr_map.get(&e.hilbert_id).map(|v| v.as_slice()).unwrap_or(&[]);
            let Some(hit) = resolve_house_on_street(e, hn, addrs) else {
                continue;
            };
            let (lat, lon, match_level, layer_str, apn, pc, bonus) = match hit {
                HouseHit::Parcel(a) => (
                    a.lat,
                    a.lon,
                    "parcel",
                    "parcel",
                    if a.apn.is_empty() { None } else { Some(a.apn.clone()) },
                    if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                    2.4,
                ),
                HouseHit::Rooftop(a) => (
                    a.lat,
                    a.lon,
                    "rooftop",
                    "address",
                    None,
                    if a.postcode.is_empty() { None } else { Some(a.postcode.clone()) },
                    2.0,
                ),
                HouseHit::Interpolated { lat, lon, postcode } => {
                    (lat, lon, "interpolated", "address", None, postcode, 1.2)
                }
            };
            let mut comps = resolve_txg_admin_hierarchy(&macros, &locals, lat, lon);
            if comps.postcode.is_none() {
                comps.postcode = pc;
            }
            comps.housenumber = Some(hn.clone());
            comps.street = Some(e.name.clone());
            let name = format!("{hn} {}", e.name);
            let label = format_address_label(&name, &comps);
            if let Some(ref cp) = ctx_prefix {
                if !normalize_attribute(&label).contains(cp) {
                    continue;
                }
            }
            let score = 4.5 + bonus + e.popularity() + focus_proximity_bias(focus_pt, lat, lon);
            let hl = compute_highlights(&label, trimmed);
            results.push(TxgHit {
                label,
                name,
                lat,
                lon,
                layer: layer_str.to_string(),
                match_level: match_level.to_string(),
                confidence: (score / 9.5).clamp(0.35, 0.99),
                score,
                shard_id: root.shard_id.clone(),
                housenumber: Some(hn.clone()),
                unit: None,
                apn,
                postcode: comps.postcode.clone(),
                highlights: hl,
                matched_tokens: vec![street_prefix.clone()],
                conflicting_tokens: Vec::new(),
                components: Some(comps),
            });
        } else {
            let comps = resolve_txg_admin_hierarchy(&macros, &locals, e.lat, e.lon);
            let label = format_address_label(&e.name, &comps);
            let score = 4.0 + e.popularity() * 2.0 + focus_proximity_bias(focus_pt, e.lat, e.lon);
            let hl = compute_highlights(&label, trimmed);
            results.push(TxgHit {
                label,
                name: e.name.clone(),
                lat: e.lat,
                lon: e.lon,
                layer: layer_name(e.layer).to_string(),
                match_level: layer_name(e.layer).to_string(),
                confidence: (score / 8.5).clamp(0.30, 0.96),
                score,
                shard_id: root.shard_id.clone(),
                housenumber: None,
                unit: None,
                apn: None,
                postcode: comps.postcode.clone(),
                highlights: hl,
                matched_tokens: vec![street_prefix.clone()],
                conflicting_tokens: Vec::new(),
                components: Some(comps),
            });
        }
    }

    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    results.truncate(limit);

    Ok(Step::Done(TxgSearchResponse {
        query: prefix.to_string(),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

// ---------------------------------------------------------------------------
// Internal Helpers: Routing, TEXSPACE DFS, Address Resolution, Boundary PIP
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SpanCandidate {
    norm: String,
    mask: u64,
    token_len: usize,
}

#[derive(Clone, Debug)]
struct Interp {
    amr_indices: Vec<usize>,
    mask: u64,
    idf_sum: f64,
    focus: S2Footprint,
    focus_area_sr: f64,
}

struct ShardInterpPlan {
    #[allow(dead_code)]
    shard_idx: usize,
    interp_entities: Vec<(Interp, Vec<u32>)>,
    entity_ids: Vec<u32>,
    rescue_s2_cells: Vec<u64>,
}

fn detect_housenumber(tokens: &[String]) -> (Option<String>, Option<usize>) {
    if tokens.len() < 2 {
        return (None, None);
    }
    let first = &tokens[0];
    if looks_like_housenumber(first) {
        return (Some(normalize_housenumber(first)), Some(0));
    }
    // European pattern: `<street> <housenumber> ...` (e.g. `Friedrichstraße 43, Berlin`)
    for (i, tok) in tokens.iter().enumerate().take(tokens.len().min(5)).skip(1) {
        if looks_like_housenumber(tok) && tok.len() <= 4 && !looks_like_postcode(tok) {
            return (Some(normalize_housenumber(tok)), Some(i));
        }
    }
    (None, None)
}

fn looks_like_housenumber(tok: &str) -> bool {
    let norm = normalize_housenumber(tok);
    if norm.is_empty() || norm.len() > 6 {
        return false;
    }
    let digits: String = norm.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() || digits.len() > 5 {
        return false;
    }
    let Ok(v) = digits.parse::<u64>() else {
        return false;
    };
    (1..=99_999).contains(&v) && norm.chars().filter(|c| c.is_ascii_alphabetic()).count() <= 1
}

fn looks_like_postcode(tok: &str) -> bool {
    tok.len() == 5 && tok.chars().all(|c| c.is_ascii_digit())
}

fn enumerate_query_spans(tokens: &[String], hn_idx: Option<usize>) -> Vec<SpanCandidate> {
    let mut out = Vec::new();
    let mut seen: HashSet<(String, u64)> = HashSet::new();
    let n = tokens.len().min(60);

    for i in 0..n {
        if Some(i) == hn_idx {
            continue;
        }
        let mut mask = 0u64;
        let mut parts: Vec<&str> = Vec::new();
        for (j, tok) in tokens.iter().enumerate().take((i + 4).min(n)).skip(i) {
            if Some(j) == hn_idx {
                break;
            }
            mask |= 1u64 << j;
            parts.push(tok);
            let raw = parts.join(" ");
            let norm = normalize_attribute(&raw);
            if norm.len() < 2 {
                continue;
            }
            if seen.insert((norm.clone(), mask)) {
                out.push(SpanCandidate {
                    norm: norm.clone(),
                    mask,
                    token_len: parts.len(),
                });
            }
            // Strip directional prefix variant (`n mission st` -> `mission st`).
            if let Some(stripped) = strip_directional_affix(&norm) {
                if stripped.len() >= 2 && seen.insert((stripped.clone(), mask)) {
                    out.push(SpanCandidate {
                        norm: stripped,
                        mask,
                        token_len: parts.len(),
                    });
                }
            }
            // Non-Latin romanization variants.
            if !raw.is_ascii() {
                for rom in romanize_to_latin_variants(&raw) {
                    let rn = normalize_attribute(&rom);
                    if rn.len() >= 2 && seen.insert((rn.clone(), mask)) {
                        out.push(SpanCandidate {
                            norm: rn,
                            mask,
                            token_len: parts.len(),
                        });
                    }
                }
            }
        }
    }
    out
}

type RoutedShardList = Vec<(String, Option<u32>)>;

fn route_query_shards(
    router_path: &str,
    router: &RouterRoot,
    cache: &mut TxgCache,
    spans: &[SpanCandidate],
    focus_pt: Option<(f64, f64)>,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RoutedShardList>> {
    let mut needed: Vec<BlockRef> = Vec::new();
    for sc in spans {
        if let Some(f) = router.find_attr_block(&sc.norm) {
            if !needed.contains(&f.block) {
                needed.push(f.block);
            }
        }
    }
    let mut block_map: HashMap<u64, Vec<AttrShardRow>> = HashMap::new();
    for bref in needed {
        if let Some(rows) = cache.get_router_attr_block(router_path, router.compression, bref, missing)? {
            block_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    // Score each shard by total distinct token bitmask covered across matched routing attributes.
    let mut shard_masks: Vec<u64> = vec![0u64; router.shards.len()];
    let mut shard_weight: Vec<f64> = vec![0.0; router.shards.len()];
    for sc in spans {
        let Some(f) = router.find_attr_block(&sc.norm) else {
            continue;
        };
        let Some(rows) = block_map.get(&f.block.offset) else {
            continue;
        };
        if let Ok(idx) = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(&sc.norm)) {
            let sm = rows[idx].shard_mask;
            let pop = sm.count_ones().max(1) as f64;
            let idf = (128.0 / pop).ln() + 1.0;
            let mut m = sm;
            while m != 0 {
                let bit = m.trailing_zeros() as usize;
                if bit < router.shards.len() {
                    shard_masks[bit] |= sc.mask;
                    shard_weight[bit] += idf * (sc.token_len as f64);
                }
                m &= m - 1;
            }
        }
    }

    let mut ranked: Vec<(usize, u32, f64)> = (0..router.shards.len())
        .filter(|&i| shard_masks[i] != 0)
        .map(|i| {
            let cov = shard_masks[i].count_ones();
            let prox = focus_pt
                .map(|(la, lo)| {
                    let d_km = dist_to_shard_bbox_km(la, lo, &router.shards[i]);
                    2.5 / (1.0 + d_km / 60.0)
                })
                .unwrap_or(0.0);
            (i, cov, shard_weight[i] + prox)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.total_cmp(&a.2)));

    // Keep top 2 shards (or 1 when #1 strictly covers more query tokens than #2!).
    let take_n = if ranked.len() >= 2 && ranked[0].1 > ranked[1].1 {
        1
    } else {
        ranked.len().min(2)
    };
    let mut out: Vec<(String, Option<u32>)> = ranked
        .into_iter()
        .take(take_n)
        .map(|(i, _, _)| {
            let s = &router.shards[i];
            (s.rel_path.clone(), Some(s.shard_root_end))
        })
        .collect();

    if out.is_empty() {
        if let Some((la, lo)) = focus_pt {
            if let Some(s) = pick_shard_for_point(&router.shards, la, lo) {
                out.push((s.rel_path.clone(), Some(s.shard_root_end)));
            }
        }
    }
    Ok(Some(out))
}

fn run_texspace_dfs(amrs: &[(SpanCandidate, AttrRow)], max_results: usize) -> Vec<Interp> {
    if amrs.is_empty() {
        return Vec::new();
    }
    // Sort highest-IDF, longest-span attributes first to prune DFS aggressively.
    let mut order: Vec<usize> = (0..amrs.len()).collect();
    order.sort_by(|&a, &b| {
        amrs[b]
            .0
            .token_len
            .cmp(&amrs[a].0.token_len)
            .then_with(|| amrs[b].1.idf_q8.cmp(&amrs[a].1.idf_q8))
    });
    order.truncate(24);

    let mut out: Vec<Interp> = Vec::new();
    let mut states = 0usize;
    let max_states = 400usize;

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        pos: usize,
        order: &[usize],
        amrs: &[(SpanCandidate, AttrRow)],
        cur_indices: &mut Vec<usize>,
        cur_mask: u64,
        cur_idf: f64,
        cur_focus: Option<&S2Footprint>,
        states: &mut usize,
        max_states: usize,
        out: &mut Vec<Interp>,
    ) {
        if *states >= max_states {
            return;
        }
        if let Some(fp) = cur_focus {
            out.push(Interp {
                amr_indices: cur_indices.clone(),
                mask: cur_mask,
                idf_sum: cur_idf,
                focus: fp.clone(),
                focus_area_sr: fp.area_steradians(),
            });
        }
        if cur_indices.len() >= 5 {
            return;
        }
        for k in pos..order.len() {
            if *states >= max_states {
                break;
            }
            let ai = order[k];
            let (sc, row) = &amrs[ai];
            if (cur_mask & sc.mask) != 0 {
                continue;
            }
            *states += 1;
            let next_fp = match cur_focus {
                None => row.footprint.clone(),
                Some(fp) => {
                    let inter = fp.intersect(&row.footprint);
                    if inter.is_empty() {
                        continue;
                    }
                    inter
                }
            };
            cur_indices.push(ai);
            dfs(
                k + 1,
                order,
                amrs,
                cur_indices,
                cur_mask | sc.mask,
                cur_idf + row.idf(),
                Some(&next_fp),
                states,
                max_states,
                out,
            );
            cur_indices.pop();
        }
    }

    let mut cur = Vec::new();
    dfs(0, &order, amrs, &mut cur, 0, 0.0, None, &mut states, max_states, &mut out);

    out.sort_by(|a, b| {
        b.mask
            .count_ones()
            .cmp(&a.mask.count_ones())
            .then_with(|| b.idf_sum.total_cmp(&a.idf_sum))
            .then_with(|| a.focus_area_sr.total_cmp(&b.focus_area_sr))
    });
    // Deduplicate identical `(mask, amr_indices)` plans.
    out.truncate(max_results);
    out
}

fn footprint_to_ranges(fp: &S2Footprint) -> Vec<(u64, u64)> {
    fp.cells()
        .iter()
        .map(|&c| {
            let cid = CellId(c);
            (cid.range_min().0, cid.range_max().0)
        })
        .collect()
}

#[inline]
fn cell_overlaps_ranges(cell: u64, ranges: &[(u64, u64)]) -> bool {
    let cid = CellId(cell);
    let cmin = cid.range_min().0;
    let cmax = cid.range_max().0;
    ranges.iter().any(|&(rmin, rmax)| cmin <= rmax && cmax >= rmin)
}

#[inline]
fn block_overlaps_ranges(first: u64, last: u64, ranges: &[(u64, u64)]) -> bool {
    let fmin = CellId(first).range_min().0;
    let lmax = CellId(last).range_max().0;
    ranges.iter().any(|&(rmin, rmax)| fmin <= rmax && lmax >= rmin)
}

fn count_unmatched_tokens(tokens: &[String], hn_idx: Option<usize>, mask: u64) -> usize {
    tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != hn_idx && (mask & (1u64 << (*i).min(63))) == 0)
        .count()
}

enum HouseHit<'a> {
    Parcel(&'a TxgAddr),
    Rooftop(&'a TxgAddr),
    Interpolated {
        lat: f64,
        lon: f64,
        postcode: Option<String>,
    },
}

fn resolve_house_on_street<'a>(
    street: &TxgEntity,
    hn: &str,
    addrs: &'a [TxgAddr],
) -> Option<HouseHit<'a>> {
    let hn_norm = normalize_housenumber(hn);
    // 1. Exact parcel or rooftop hit.
    if let Some(exact) = addrs
        .iter()
        .find(|a| normalize_housenumber(&a.housenumber) == hn_norm)
    {
        return Some(if exact.is_parcel {
            HouseHit::Parcel(exact)
        } else {
            HouseHit::Rooftop(exact)
        });
    }
    // 2. Numeric bracket interpolation between two rooftop anchors on the same street!
    let target_num: i64 = hn_norm
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()?;
    let mut below: Option<(i64, &TxgAddr)> = None;
    let mut above: Option<(i64, &TxgAddr)> = None;
    for a in addrs {
        let Ok(n) = a
            .housenumber
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<i64>()
        else {
            continue;
        };
        if n < target_num && below.is_none_or(|(bn, _)| n > bn) {
            below = Some((n, a));
        } else if n > target_num && above.is_none_or(|(an, _)| n < an) {
            above = Some((n, a));
        }
    }
    if let (Some((bn, ba)), Some((an, aa))) = (below, above) {
        if an > bn && (an - bn) <= 400 && haversine_meters(ba.lat, ba.lon, aa.lat, aa.lon) <= 1_200.0 {
            let t = ((target_num - bn) as f64 / (an - bn) as f64).clamp(0.0, 1.0);
            let lat = ba.lat + t * (aa.lat - ba.lat);
            let lon = ba.lon + t * (aa.lon - ba.lon);
            let pc = if !ba.postcode.is_empty() {
                Some(ba.postcode.clone())
            } else if !aa.postcode.is_empty() {
                Some(aa.postcode.clone())
            } else {
                None
            };
            return Some(HouseHit::Interpolated {
                lat,
                lon,
                postcode: pc,
            });
        }
    }
    // 3. Nearest anchor extrapolation within +/- 20 numbers.
    let nearest = [below, above]
        .into_iter()
        .flatten()
        .min_by_key(|(n, _)| (n - target_num).abs());
    if let Some((n, a)) = nearest {
        if (n - target_num).abs() <= 20 {
            return Some(HouseHit::Interpolated {
                lat: a.lat,
                lon: a.lon,
                postcode: if a.postcode.is_empty() {
                    None
                } else {
                    Some(a.postcode.clone())
                },
            });
        }
    }
    // 4. Midpoint of street polyline if available.
    if !street.polyline.is_empty() {
        let mid = street.polyline[street.polyline.len() / 2];
        return Some(HouseHit::Interpolated {
            lat: mid.0,
            lon: mid.1,
            postcode: None,
        });
    }
    None
}

/// Boundary-respecting admin hierarchy resolver (exact PIP + 120m polygon exclusion +
/// consolidated city-county / city-state promotion + 400m point-only neighbourhood guard).
fn resolve_txg_admin_hierarchy(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
) -> TxgComponents {
    let mut comps = TxgComponents::default();

    let pick_macro = |layer: u8| -> Option<(f64, &TxgAdmin)> {
        let mut best_exact: Option<(f64, &TxgAdmin)> = None;
        let mut best_sliver: Option<(f64, f64, &TxgAdmin)> = None;
        for a in macros.iter().filter(|a| a.layer == layer) {
            let Some(ref g) = a.geometry else {
                continue;
            };
            if geom_contains_point(g, lat, lon) {
                let area = geom_bbox_area(g);
                if best_exact.is_none_or(|(pa, _)| area < pa) {
                    best_exact = Some((area, a));
                }
            } else if best_exact.is_none() {
                let em = point_to_poly_edge_m(lat, lon, g);
                if em <= POLYGON_BORDER_TOLERANCE_M {
                    let area = geom_bbox_area(g);
                    if best_sliver.is_none_or(|(pd, _, _)| em < pd) {
                        best_sliver = Some((em, area, a));
                    }
                }
            }
        }
        best_exact.or_else(|| best_sliver.map(|(_, area, a)| (area, a)))
    };

    let county_pip = pick_macro(LAYER_COUNTY);
    let region_pip = pick_macro(LAYER_REGION);
    let country_pip = pick_macro(LAYER_COUNTRY);

    if let Some((_, c)) = county_pip {
        comps.county = Some(c.name.clone());
    }
    if let Some((_, r)) = region_pip {
        comps.region = Some(r.name.clone());
    }
    if let Some((_, co)) = country_pip {
        comps.country = Some(co.name.clone());
    }

    // Resolve `Locality` across BOTH `macros` (where Locality lives in v1+) and `locals` with strict
    // polygon exclusion + consolidated city-county/city-state promotion!
    let mut best_loc: Option<(bool, bool, f64, f64, &TxgAdmin)> = None; // (pip, sliver, area, dist, admin)
    let mut loc_fallbacks: Vec<(bool, f64, &TxgAdmin)> = Vec::new();
    for a in macros
        .iter()
        .chain(locals.iter())
        .filter(|a| a.layer == LAYER_LOCALITY)
    {
        let has_poly = a.geometry.is_some();
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let dist = haversine_meters(lat, lon, a.lat, a.lon);
        let (sliver, eff_dist) = if contains {
            (false, dist)
        } else if has_poly {
            let em = a.geometry.as_ref().map(|g| point_to_poly_edge_m(lat, lon, g)).unwrap_or(f64::INFINITY);
            if em > POLYGON_BORDER_TOLERANCE_M {
                continue;
            }
            (true, em)
        } else {
            if dist > 20_000.0 {
                continue;
            }
            (false, dist)
        };
        let area = if contains {
            a.geometry.as_ref().map(geom_bbox_area).unwrap_or(f64::INFINITY)
        } else {
            f64::INFINITY
        };
        if !contains {
            loc_fallbacks.push((sliver, eff_dist, a));
        }
        let better = match best_loc {
            None => true,
            Some((pc, ps, pa, pd, _)) => {
                if contains != pc {
                    contains
                } else if contains {
                    area < pa
                } else if sliver != ps {
                    sliver
                } else {
                    eff_dist < pd
                }
            }
        };
        if better {
            best_loc = Some((contains, sliver, area, eff_dist, a));
        }
    }

    let mut locality_is_pip = best_loc.is_some_and(|b| b.0);
    if !locality_is_pip {
        // Consolidated city-county (`County` area < 0.50 deg²) or city-state (`Region` area < 1.50 deg²).
        let encs = [
            county_pip.filter(|(a, _)| *a < 0.50),
            region_pip.filter(|(a, _)| *a < 1.50),
        ];
        for (area, enc) in encs.into_iter().flatten() {
            let en = normalize_attribute(&enc.name);
            if let Some(&(_, d, matched)) = loc_fallbacks.iter().find(|(slv, _, l)| {
                !slv && normalize_attribute(&l.name) == en
                    && enc.geometry.as_ref().is_some_and(|g| {
                        geom_contains_point(g, l.lat, l.lon)
                            || point_to_poly_edge_m(l.lat, l.lon, g) <= 500.0
                    })
            }) {
                best_loc = Some((true, false, area, d, matched));
                locality_is_pip = true;
                break;
            }
        }
        // Cross-county guard on point-only localities.
        if !locality_is_pip {
            if let Some((_, cty)) = county_pip {
                let mut best_in: Option<(bool, f64, &TxgAdmin)> = None;
                for &(slv, d, a) in &loc_fallbacks {
                    let ok = slv
                        || cty.geometry.as_ref().is_some_and(|g| geom_contains_point(g, a.lat, a.lon))
                        || (a.popularity() >= 0.85 && d <= 10_000.0);
                    if ok && best_in.is_none_or(|(ps, pd, _)| (slv && !ps) || (slv == ps && d < pd)) {
                        best_in = Some((slv, d, a));
                    }
                }
                if let Some((slv, d, a)) = best_in {
                    best_loc = Some((false, slv, f64::INFINITY, d, a));
                }
            }
        }
    }
    if let Some((_, _, _, _, a)) = best_loc {
        comps.locality = Some(a.name.clone());
    }

    // PostalCode (exact PIP or closest <= 1.2 km so distant micro-postcodes never mislabel).
    let mut best_pc: Option<(bool, f64, &TxgAdmin)> = None;
    for a in locals.iter().filter(|a| a.layer == LAYER_POSTALCODE) {
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        if !contains && d > 1_200.0 {
            continue;
        }
        if best_pc.is_none_or(|(pc, pd, _)| (contains && !pc) || (contains == pc && d < pd)) {
            best_pc = Some((contains, d, a));
        }
    }
    if let Some((_, _, pc)) = best_pc {
        comps.postcode = Some(pc.name.clone());
    }

    // Neighbourhood / Macrohood (exact PIP or <= 400m point-only!).
    let mut best_nb: Option<(bool, f64, &TxgAdmin)> = None;
    for a in locals
        .iter()
        .filter(|a| matches!(a.layer, LAYER_NEIGHBOURHOOD | LAYER_MACROHOOD))
    {
        let has_poly = a.geometry.is_some();
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let d = haversine_meters(lat, lon, a.lat, a.lon);
        if !contains {
            if has_poly {
                let em = a.geometry.as_ref().map(|g| point_to_poly_edge_m(lat, lon, g)).unwrap_or(f64::INFINITY);
                if em > POLYGON_BORDER_TOLERANCE_M {
                    continue;
                }
            } else if d > 400.0 && comps.locality.is_some() {
                continue;
            }
        }
        if best_nb.is_none_or(|(pc, pd, _)| (contains && !pc) || (contains == pc && d < pd)) {
            best_nb = Some((contains, d, a));
        }
    }
    if let Some((_, _, nb)) = best_nb {
        comps.neighbourhood = Some(nb.name.clone());
    }

    comps
}

fn enrich_components_from_matched(comps: &mut TxgComponents, matched: &[&TxgEntity]) {
    for e in matched {
        match e.layer {
            LAYER_LOCALITY if comps.locality.is_none() => comps.locality = Some(e.name.clone()),
            LAYER_POSTALCODE => comps.postcode = Some(e.name.clone()),
            LAYER_REGION if comps.region.is_none() => comps.region = Some(e.name.clone()),
            LAYER_COUNTRY if comps.country.is_none() => comps.country = Some(e.name.clone()),
            _ => {}
        }
    }
}

fn format_address_label(base: &str, c: &TxgComponents) -> String {
    let mut parts = vec![base.to_string()];
    let base_l = base.to_lowercase();
    for val in [
        c.locality.as_ref(),
        c.postcode.as_ref(),
        c.region.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if !val.is_empty()
            && !base_l.contains(&val.to_lowercase())
            && !parts.iter().any(|p| p.eq_ignore_ascii_case(val))
        {
            parts.push(val.clone());
        }
    }
    parts.join(", ")
}

fn format_postal_lines(c: &TxgComponents, fallback_name: &str) -> Vec<String> {
    let mut line1 = match (&c.housenumber, &c.street) {
        (Some(hn), Some(st)) => format!("{hn} {st}"),
        (None, Some(st)) => st.clone(),
        _ => fallback_name.to_string(),
    };
    if let Some(ref u) = c.unit {
        if !u.is_empty() {
            line1 = format!("{line1} {u}");
        }
    }
    let mut lines = vec![line1];
    let mut line2 = String::new();
    if let Some(ref loc) = c.locality {
        line2.push_str(loc);
    }
    if let Some(ref reg) = c.region {
        if !line2.is_empty() {
            line2.push_str(", ");
        }
        line2.push_str(reg);
    }
    if let Some(ref pc) = c.postcode {
        if !line2.is_empty() {
            line2.push(' ');
        }
        line2.push_str(pc);
    }
    if !line2.is_empty() {
        lines.push(line2);
    }
    lines
}

fn split_street_and_ctx(rest: &[String]) -> (String, Option<String>) {
    for (i, tok) in rest.iter().enumerate() {
        if i >= 1 && is_bare_street_affix(tok) && !matches!(tok.as_str(), "n" | "s" | "e" | "w") {
            let st = normalize_attribute(&rest[..=i].join(" "));
            let ctx = if i + 1 < rest.len() {
                Some(normalize_attribute(&rest[i + 1..].join(" ")))
            } else {
                None
            };
            return (st, ctx);
        }
    }
    (normalize_attribute(&rest.join(" ")), None)
}

fn compute_highlights(label: &str, query: &str) -> Vec<[usize; 2]> {
    let q_toks: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    if q_toks.is_empty() {
        return Vec::new();
    }
    let lower: Vec<char> = label.to_lowercase().chars().collect();
    let mut spans: Vec<[usize; 2]> = Vec::new();
    for qt in &q_toks {
        let qchars: Vec<char> = qt.chars().collect();
        if qchars.is_empty() || qchars.len() > lower.len() {
            continue;
        }
        for i in 0..=(lower.len() - qchars.len()) {
            let boundary_ok = i == 0 || !lower[i - 1].is_alphanumeric();
            if boundary_ok && lower[i..i + qchars.len()] == qchars[..] {
                spans.push([i, i + qchars.len()]);
                break;
            }
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<[usize; 2]> = Vec::new();
    for sp in spans {
        if let Some(last) = merged.last_mut() {
            if sp[0] <= last[1] + 1 {
                last[1] = last[1].max(sp[1]);
                continue;
            }
        }
        merged.push(sp);
    }
    merged
}

fn layer_specificity_rank(layer: u8) -> u8 {
    match layer {
        LAYER_PARCEL => 12,
        LAYER_ADDRESS => 11,
        LAYER_STREET => 10,
        LAYER_VENUE => 9,
        LAYER_LANDMARK | LAYER_CAMPUS => 8,
        LAYER_POSTALCODE => 7,
        LAYER_MICROHOOD | LAYER_NEIGHBOURHOOD | LAYER_MACROHOOD => 6,
        LAYER_LOCALITY => 5,
        LAYER_COUNTY => 4,
        LAYER_REGION => 3,
        LAYER_COUNTRY => 2,
        _ => 1,
    }
}

fn focus_proximity_bias(focus_pt: Option<(f64, f64)>, lat: f64, lon: f64) -> f64 {
    match focus_pt {
        Some((fla, flo)) => {
            let d_km = haversine_meters(fla, flo, lat, lon) / 1000.0;
            0.85 / (1.0 + d_km / 25.0) + 0.65 / (1.0 + d_km / 400.0)
        }
        None => 0.0,
    }
}

fn pick_shard_for_point(
    shards: &[ShardCatalogEntry],
    lat: f64,
    lon: f64,
) -> Option<&ShardCatalogEntry> {
    shards
        .iter()
        .filter(|s| lat >= s.min_lat && lat <= s.max_lat && lon >= s.min_lon && lon <= s.max_lon)
        .min_by(|a, b| {
            let area_a = (a.max_lat - a.min_lat).abs() * (a.max_lon - a.min_lon).abs();
            let area_b = (b.max_lat - b.min_lat).abs() * (b.max_lon - b.min_lon).abs();
            area_a.total_cmp(&area_b)
        })
        .or_else(|| {
            shards.iter().min_by(|a, b| {
                dist_to_shard_bbox_km(lat, lon, a).total_cmp(&dist_to_shard_bbox_km(lat, lon, b))
            })
        })
}

fn dist_to_shard_bbox_km(lat: f64, lon: f64, s: &ShardCatalogEntry) -> f64 {
    let cla = lat.clamp(s.min_lat, s.max_lat);
    let clo = lon.clamp(s.min_lon, s.max_lon);
    haversine_meters(lat, lon, cla, clo) / 1000.0
}

fn entity_dist_m(lat: f64, lon: f64, e: &TxgEntity) -> f64 {
    if e.polyline.len() >= 2 {
        let ls = LineString::from(
            e.polyline
                .iter()
                .map(|&(la, lo)| Coord { x: lo, y: la })
                .collect::<Vec<_>>(),
        );
        point_to_linestring_m(lat, lon, &ls)
    } else {
        haversine_meters(lat, lon, e.lat, e.lon)
    }
}

fn geom_contains_point(geom: &Geometry<f64>, lat: f64, lon: f64) -> bool {
    let pt = Point::new(lon, lat);
    match geom {
        Geometry::Polygon(p) => p.contains(&pt),
        Geometry::MultiPolygon(mp) => mp.contains(&pt),
        _ => false,
    }
}

fn geom_bbox_area(geom: &Geometry<f64>) -> f64 {
    geom.bounding_rect()
        .map(|r| (r.max().x - r.min().x).abs() * (r.max().y - r.min().y).abs())
        .unwrap_or(f64::INFINITY)
}

fn point_to_poly_edge_m(lat: f64, lon: f64, geom: &Geometry<f64>) -> f64 {
    if let Some(r) = geom.bounding_rect() {
        let cos_lat = lat.to_radians().cos().abs().max(0.2);
        let pad_lat = 0.002;
        let pad_lon = pad_lat / cos_lat;
        if lat < r.min().y - pad_lat
            || lat > r.max().y + pad_lat
            || lon < r.min().x - pad_lon
            || lon > r.max().x + pad_lon
        {
            return f64::INFINITY;
        }
    }
    match geom {
        Geometry::Polygon(p) => point_to_linestring_m(lat, lon, p.exterior()),
        Geometry::MultiPolygon(mp) => mp
            .0
            .iter()
            .map(|p| point_to_linestring_m(lat, lon, p.exterior()))
            .fold(f64::INFINITY, f64::min),
        _ => f64::INFINITY,
    }
}

fn point_to_linestring_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    if ls.0.len() < 2 {
        return ls
            .0
            .first()
            .map(|c| haversine_meters(lat, lon, c.y, c.x))
            .unwrap_or(f64::INFINITY);
    }
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let (a, b) = (w[0], w[1]);
        let dx = (b.x - a.x) * cos_lat;
        let dy = b.y - a.y;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a.x) * cos_lat * dx + (lat - a.y) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = haversine_meters(lat, lon, a.y + t * (b.y - a.y), a.x + t * (b.x - a.x));
        if d < best {
            best = d;
        }
    }
    best
}

/// Helper to deduplicate and coalesce adjacent Range requests if desired (currently keeps exact
/// deterministic block ranges so CDN edge caching hits 100% identically across callers!).
#[allow(dead_code)]
fn _dedup_ranges(reqs: Vec<RangeReq>) -> Vec<RangeReq> {
    let mut map: BTreeMap<(String, u64, u32), RangeReq> = BTreeMap::new();
    for r in reqs {
        map.entry((r.path.clone(), r.offset, r.len)).or_insert(r);
    }
    map.into_values().collect()
}

/// Convenience helper for synchronous transports (`FileRangeSource`, tests, CLI).
pub fn run_sync<T, F, S>(
    cache: &mut TxgCache,
    source: &S,
    mut step_fn: F,
) -> Result<T>
where
    S: crate::RangeSource,
    F: FnMut(&mut TxgCache) -> Result<Step<T>>,
{
    cache.begin_query();
    for _ in 0..16 {
        match step_fn(cache)? {
            Step::Done(val) => return Ok(val),
            Step::NeedRanges(reqs) => {
                if reqs.is_empty() {
                    bail!("TXG Sans-I/O step returned empty NeedRanges");
                }
                let fetched = source.read_ranges(&reqs)?;
                cache.insert_ranges(reqs.into_iter().zip(fetched).collect());
            }
        }
    }
    bail!("TXG query exceeded max Sans-I/O round-trips (16)")
}
