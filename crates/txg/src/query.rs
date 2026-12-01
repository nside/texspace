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
    decode_full_plus_code, decompound_street_variants, double_metaphone, extract_sub_premise,
    fuzzy_canonicalize_suffix_subseq, is_bare_street_affix, is_international_postal_token,
    normalize_attribute, normalize_housenumber, parse_direct_coordinate,
    romanize_to_latin_variants, strip_directional_affix, tokenize,
};

use crate::codec::*;
use crate::format::*;
use crate::text_helpers::*;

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgPrefetchResponse {
    pub router_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_path: Option<String>,
    pub macro_admins_loaded: usize,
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

    // Tokenize intact (preserves token positions for paren bridging, sub-premise masking, and
    // deferred house-number adjacency matching!).
    let tokens = tokenize(trimmed);
    if tokens.is_empty() {
        return Ok(Step::Done(TxgSearchResponse {
            query: query.to_string(),
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }
    let sub_premise = extract_sub_premise(trimmed, &tokens);
    let unit_display = sub_premise.as_ref().map(|u| u.display.clone());
    let mut unit_mask = sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0);
    // Also mask additional multi-unit designator pairs (`Unit 7, Level 6`, `Unit 750 Bldg 7`).
    for i in 0..tokens.len().min(63) {
        if (unit_mask & (1u64 << i)) == 0
            && is_unit_designator(&tokens[i])
            && tokens.get(i + 1).is_some_and(|n| {
                !n.is_empty()
                    && n.len() <= 6
                    && n.bytes().any(|b| b.is_ascii_digit())
                    && n.bytes().all(|b| b.is_ascii_alphanumeric())
            })
        {
            // Keep leading `unit`/`level`/`bldg` masked when another numeric token exists.
            let has_other_num = tokens.iter().enumerate().any(|(j, t)| {
                j != i + 1
                    && (j >= 64 || (unit_mask & (1u64 << j)) == 0)
                    && !t.is_empty()
                    && t.bytes().any(|b| b.is_ascii_digit())
            });
            if has_other_num {
                unit_mask |= 1u64 << i;
                if i + 1 < 64 {
                    unit_mask |= 1u64 << (i + 1);
                }
            }
        }
    }
    let paren_mask = compute_mid_paren_mask(trimmed, &tokens);
    let spans = build_query_spans(&tokens, unit_mask, paren_mask);
    let query_postcodes = extract_query_postcodes(&tokens, unit_mask);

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
                &tokens,
                &spans,
                opts.focus_lat.zip(opts.focus_lon),
                &mut missing,
            )?
            else {
                // Speculative RTT overlap: when the caller supplied a `focus` coordinate and we're
                // already waiting on `router.txg` ATTR blocks, piggyback the enclosing focus shard's
                // root header in the exact same parallel RTT!
                if let Some((fla, flo)) = opts.focus_lat.zip(opts.focus_lon) {
                    if let Some(sd) = pick_shard_for_point(&router.shards, fla, flo) {
                        let _ = cache.ensure_shard(&sd.rel_path, Some(sd.shard_root_end), &mut missing);
                    }
                }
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
    let mut shard_attr_hits: Vec<Vec<MatchedAmr>> = Vec::with_capacity(roots.len());
    let mut shard_macros: Vec<Vec<TxgAdmin>> = Vec::with_capacity(roots.len());
    let has_multi_numeric = tokens
        .iter()
        .enumerate()
        .filter(|&(i, t)| {
            (i >= 64 || (unit_mask & (1u64 << i)) == 0)
                && !t.is_empty()
                && t.bytes().all(|b| b.is_ascii_digit())
        })
        .count()
        >= 2;
    for (sp, root) in &roots {
        let mut needed_fences: Vec<BlockRef> = Vec::new();
        for sc in &spans {
            for (lk, _, _, _) in &sc.lookups {
                if let Some(f) = find_str_fence(&root.attr_fences, lk) {
                    if !needed_fences.contains(&f.block) {
                        needed_fences.push(f.block);
                    }
                }
            }
        }
        let mut block_map: HashMap<u64, Vec<AttrRow>> = HashMap::new();
        for bref in needed_fences {
            if let Some(rows) =
                cache.get_shard_attr_block(sp, root.compression, bref, &mut missing)?
            {
                block_map.insert(bref.offset, rows);
            }
        }
        let macros = cache
            .get_shard_admin_block(sp, root.compression, root.macro_admin_block, &mut missing)?
            .unwrap_or_default();
        shard_macros.push(macros);

        let mut matched_amrs: Vec<MatchedAmr> = Vec::new();
        if missing.is_empty() {
            let lookup_row = |key: &str| -> Option<AttrRow> {
                let f = find_str_fence(&root.attr_fences, key)?;
                let rows = block_map.get(&f.block.offset)?;
                let idx = rows.binary_search_by(|r| r.norm.as_str().cmp(key)).ok()?;
                Some(rows[idx].clone())
            };
            for sc in &spans {
                // Skip Polish `XX-YYY PL` postcode + country tail (`"107 pl"` is Poland, NEVER 107th Place!).
                if is_polish_postcode_pl_tail(&tokens, sc.start, sc.len) {
                    continue;
                }
                // Skip generic facility phrases when preceded by a name (`"Chalk Farm Underground Station"`).
                if sc.start > 0 && is_generic_facility_phrase(&sc.raw_norm) {
                    continue;
                }
                // Skip `"no"`/`"nr"`/`"us"` right before a route/house number (`"E US 290 Hwy"`, `"No. 397"`).
                if sc.len == 1
                    && matches!(sc.raw_norm.as_str(), "no" | "nr" | "us")
                    && tokens.get(sc.start + 1).is_some_and(|t| {
                        !t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit())
                    })
                {
                    continue;
                }
                // Skip standalone 1–3 digit pure numbers (house numbers, never standalone attrs);
                // keep 4-digit numbers only when plausible postcodes (not a lone leading US HN).
                if sc.len == 1 && sc.raw_norm.bytes().all(|b| b.is_ascii_digit()) {
                    if sc.raw_norm.len() <= 3 {
                        continue;
                    }
                    if sc.raw_norm.len() == 4
                        && (is_zip_plus4_extension(&tokens, sc.start)
                            || (sc.start == 0 && tokens.len() > 2 && !has_multi_numeric))
                    {
                        continue;
                    }
                }

                let mut matched_primary = false;
                let mut matched_fallback = false;
                let mut seen_norms: Vec<String> = Vec::new();
                for (lk, text_score, is_exact, is_coemit) in &sc.lookups {
                    if !*is_coemit && (matched_primary || matched_fallback) {
                        continue;
                    }
                    if let Some(row) = lookup_row(lk) {
                        if seen_norms.contains(&row.norm) {
                            continue;
                        }
                        seen_norms.push(row.norm.clone());
                        if *is_exact && !*is_coemit {
                            matched_primary = true;
                        } else if !*is_coemit {
                            matched_fallback = true;
                        }
                        matched_amrs.push(MatchedAmr {
                            start: sc.start,
                            len: sc.len,
                            mask: sc.mask,
                            text_score: *text_score,
                            exact: *is_exact,
                            row,
                        });
                        // Also allow a second divided-roadway / service-road alias when matched.
                        if matched_fallback
                            && !seen_norms
                                .last()
                                .is_some_and(|n| n.contains("bound") || n.contains("service rd"))
                        {
                            // Keep co-emitted aliases running, stop other fallbacks.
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

    // Stage 4: Run TEXSPACE S2 CellUnion DFS per shard + materialize entities per AMR (skipping
    // massive macro-admin spilled postings when narrower AMRs already pin the focus!).
    let mut shard_plans: Vec<ShardInterpPlan> = Vec::with_capacity(roots.len());
    for (si, ((sp, root), amrs)) in roots.iter().zip(shard_attr_hits.iter()).enumerate() {
        let mut interps = run_texspace_dfs(amrs, 24);
        if let Some(best_cov) = interps.first().map(|i| i.mask.count_ones()) {
            let min_cov = if best_cov >= 4 {
                best_cov.saturating_sub(2)
            } else if best_cov >= 2 {
                best_cov.saturating_sub(1)
            } else {
                1
            };
            interps.retain(|i| i.mask.count_ones() >= min_cov);
            interps.truncate(10);
        }

        let mut entity_ids: BTreeSet<u32> = BTreeSet::new();
        let mut interp_entities: Vec<(Interp, Vec<Vec<u32>>)> = Vec::new();
        let mut rescue_s2_cells: Vec<u64> = Vec::new();

        for interp in &interps {
            let focus_ranges = footprint_to_ranges(&interp.focus);
            let mut per_amr_vecs: Vec<Vec<u32>> = Vec::with_capacity(interp.amr_indices.len());
            let mut all_loaded = true;
            let has_narrow_amr = interp.amr_indices.len() >= 2
                && interp.amr_indices.iter().any(|&ai| {
                    let row = &amrs[ai].row;
                    row.entity_count <= 4_000 || row.footprint.area_steradians() < 1.0e-3
                });

            for &ai in &interp.amr_indices {
                let row = &amrs[ai].row;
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
                        // Skip pulling spilled postings for ultra-broad country/state AMRs when a
                        // narrower street/city/postcode AMR is already in the interpretation (the
                        // S2 footprint intersection already applied its geometric constraint!).
                        let is_ultra_broad =
                            row.entity_count > 4_000 && row.footprint.area_steradians() > 1.0e-3;
                        if !(has_narrow_amr && is_ultra_broad) {
                            let start = *first_block as usize;
                            let end = (start + *block_count as usize).min(root.post_blocks.len());
                            let max_chunks = if row.entity_count <= 4_000 { 8 } else { 3 };
                            let mut fetched_chunks = 0usize;
                            for pb in &root.post_blocks[start..end] {
                                if !block_overlaps_ranges(
                                    pb.first_s2_cell,
                                    pb.last_s2_cell,
                                    &focus_ranges,
                                ) {
                                    continue;
                                }
                                fetched_chunks += 1;
                                if fetched_chunks > max_chunks {
                                    break;
                                }
                                if let Some(pairs) = cache.get_shard_post_block(
                                    sp,
                                    root.compression,
                                    pb.block,
                                    &mut missing,
                                )? {
                                    for (c, hid) in pairs {
                                        if cell_overlaps_ranges(c, &focus_ranges) {
                                            hids.insert(hid);
                                            if hids.len() >= 64 {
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
                }
                let vec_hids: Vec<u32> = hids.into_iter().take(48).collect();
                for &hid in &vec_hids {
                    entity_ids.insert(hid);
                }
                per_amr_vecs.push(vec_hids);
            }

            if all_loaded {
                interp_entities.push((interp.clone(), per_amr_vecs));
            }
        }

        // If an unmapped house number + unmatched street words exist inside a compact admin focus,
        // plan a local Hilbert `ENTS` scan for typo/partial street rescue (0 global trigrams!).
        if let Some(top) = interps.first() {
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, top.mask | unit_mask);
            let unmatched_words = tokens
                .iter()
                .enumerate()
                .filter(|&(i, t)| {
                    i < 64
                        && ((top.mask | unit_mask) & (1u64 << i)) == 0
                        && !unmapped_hns.iter().any(|(hi, _)| *hi == i)
                        && !is_zip_plus4_extension(&tokens, i)
                        && t.chars().any(|c| c.is_alphabetic())
                })
                .count();
            if !unmapped_hns.is_empty() && unmatched_words > 0 && top.focus.cells().len() <= 32 {
                rescue_s2_cells = top.focus.cells().to_vec();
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
                if !needed_ent_fences
                    .iter()
                    .any(|x| x.block.offset == ef.block.offset)
                {
                    needed_ent_fences.push(ef);
                }
            }
        }
        let mut rescue_fences: Vec<EntFence> = Vec::new();
        for &cell in plan.rescue_s2_cells.iter().take(12) {
            let cid = CellId(cell);
            let rmin = cid.range_min().0;
            let rmax = cid.range_max().0;
            for ef in root.find_ent_blocks_for_s2_range(rmin, rmax, 4) {
                if rescue_fences.len() < 10
                    && !rescue_fences
                        .iter()
                        .any(|x| x.block.offset == ef.block.offset)
                {
                    rescue_fences.push(ef);
                }
            }
        }
        for ef in &rescue_fences {
            if !needed_ent_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset)
            {
                needed_ent_fences.push(*ef);
            }
        }

        let mut ent_map: HashMap<u32, TxgEntity> = HashMap::new();
        let mut rescue_streets: Vec<TxgEntity> = Vec::new();
        for ef in needed_ent_fences {
            let is_rescue = rescue_fences
                .iter()
                .any(|x| x.block.offset == ef.block.offset);
            if let Some(ents) =
                cache.get_shard_ent_block(sp, root.compression, ef, &mut missing)?
            {
                for e in ents {
                    if is_rescue && e.layer == LAYER_STREET {
                        rescue_streets.push(e.clone());
                    }
                    if plan.entity_ids.binary_search(&e.hilbert_id).is_ok() {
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

    // Compute global valid postal-code bitmask across ALL routed shards + likely ZIP tokens so
    // an out-of-country shard cannot evade `dropped_zip_penalty` and trailing 5-digit postcodes
    // (`93400`, `60220`) are never mistaken for house numbers!
    let mut global_query_zip_mask: u64 = 0;
    for amrs in &shard_attr_hits {
        for amr in amrs {
            if amr.exact {
                let is_num_zip = amr.len == 1
                    && (4..=5).contains(&amr.row.norm.len())
                    && amr.row.norm.bytes().all(|b| b.is_ascii_digit());
                let is_fine_zip =
                    (1..=2).contains(&amr.len) && is_fine_unit_postcode(&amr.row.norm);
                if is_num_zip || is_fine_zip {
                    global_query_zip_mask |= amr.mask;
                }
            }
        }
    }
    for (idx, tok) in tokens.iter().enumerate() {
        if idx < 64 && (unit_mask & (1u64 << idx)) == 0 && is_likely_zip_token(&tokens, idx, tok) {
            global_query_zip_mask |= 1u64 << idx;
        }
        // Split Polish/SE/JP/BR postcodes (`76 107`, `05641 000`).
        if idx + 1 < tokens.len()
            && idx < 63
            && ((unit_mask & (1u64 << idx)) == 0)
            && ((unit_mask & (1u64 << (idx + 1))) == 0)
            && idx > 0
            && tok.bytes().all(|b| b.is_ascii_digit())
            && tokens[idx + 1].bytes().all(|b| b.is_ascii_digit())
            && matches!(
                (tok.len(), tokens[idx + 1].len()),
                (2, 3) | (3, 2) | (3, 4) | (4, 3) | (5, 3)
            )
        {
            global_query_zip_mask |= (1u64 << idx) | (1u64 << (idx + 1));
        }
    }

    // Stage 6: Plan ALL `(street_hid, hn_key)` ADDR lookups + local ADMIN blocks across shards in 1 RTT!
    type RescuedStreet = (TxgEntity, String, f64, Option<(f64, f64)>);
    let mut addr_lookups: BTreeSet<(usize, u32, u64)> = BTreeSet::new();
    let mut rescued_streets_by_shard: Vec<Vec<RescuedStreet>> = vec![Vec::new(); roots.len()];

    for (si, plan) in shard_plans.iter().enumerate() {
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let mut shard_street_budget = 0usize;

        for (interp, per_amr_hids) in &plan.interp_entities {
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, interp.mask | unit_mask);
            if unmapped_hns.is_empty() {
                continue;
            }
            let (anchor, _) = compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
                let amr = &amrs[amr_idx];
                let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                    *idx < amr.start
                        && is_house_number_adjacent(&tokens, *idx, amr.start, amr.len)
                        && lh.len() <= 5
                        && (*idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                });
                let mut adj_hn_keys: Vec<u64> = Vec::new();
                for (tok_idx, hn) in &unmapped_hns {
                    if !is_house_number_adjacent(&tokens, *tok_idx, amr.start, amr.len) {
                        continue;
                    }
                    // Never hijack a trailing postal code (`93400`, `60220`) as a house number!
                    if *tok_idx >= amr.start + amr.len
                        && *tok_idx < 64
                        && (global_query_zip_mask & (1u64 << *tok_idx)) != 0
                        && (has_leading_hn || hn.len() >= 5)
                    {
                        continue;
                    }
                    for cand in collect_street_hn_candidates(
                        &tokens,
                        *tok_idx,
                        hn,
                        amr.start,
                        interp.mask | unit_mask,
                    ) {
                        let k = hn_sort_key(&cand);
                        if !adj_hn_keys.contains(&k) {
                            adj_hn_keys.push(k);
                        }
                    }
                }
                if adj_hn_keys.is_empty() {
                    continue;
                }
                let mut street_segs: Vec<&TxgEntity> = hids
                    .iter()
                    .filter_map(|hid| ent_map.get(hid))
                    .filter(|e| e.layer == LAYER_STREET && (e.flags & ENT_FLAG_HAS_ADDRS != 0))
                    .collect();
                if let Some((ala, alo)) = anchor {
                    street_segs.sort_by(|a, b| {
                        haversine_meters(a.lat, a.lon, ala, alo)
                            .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                    });
                }
                for st in street_segs.into_iter().take(16) {
                    if shard_street_budget >= 64 {
                        break;
                    }
                    shard_street_budget += 1;
                    for &k in adj_hn_keys.iter().take(3) {
                        addr_lookups.insert((si, st.hilbert_id, k));
                    }
                }
            }
        }

        // Local Hilbert token-aware fuzzy street rescue inside compact postcode/locality focus
        // (`945 Elliot Ave W` -> `Elliott Ave W`, `33 Blvd E Baudoin` -> `Blvd Edouard Baudoin`,
        // `Via Balicco 109` -> `Via Lorenzo Balicco`).
        if !shard_rescue_streets[si].is_empty() {
            if let Some((top_interp, top_per_amr)) = plan.interp_entities.first() {
                let top_mask = top_interp.mask;
                let (top_anchor, _) =
                    compute_interp_anchor(top_interp, top_per_amr, amrs, ent_map);
                let unmapped_hns = extract_unmapped_house_numbers(&tokens, top_mask | unit_mask);
                if let Some((hn_i, hn_str)) = unmapped_hns
                    .iter()
                    .find(|(idx, _)| *idx >= 64 || (global_query_zip_mask & (1u64 << *idx)) == 0)
                {
                    // Collect ONLY contiguous unmatched tokens immediately after or before `hn_i`
                    // (avoids gluing distant business/city noise words into the street string!).
                    let mut street_toks: Vec<String> = Vec::new();
                    // Prefer tokens right after `hn_i` (`945 Elliot Ave W`, `33 Blvd E Baudoin`),
                    // else tokens right before `hn_i` (`Via Balicco 109`).
                    let mut after: Vec<String> = Vec::new();
                    for j in (*hn_i + 1)..tokens.len().min(*hn_i + 6) {
                        if j < 64 && ((top_mask | unit_mask | global_query_zip_mask) & (1u64 << j)) != 0 {
                            break;
                        }
                        if is_zip_plus4_extension(&tokens, j) || is_house_number_prefix(&tokens, j) {
                            break;
                        }
                        after.push(tokens[j].clone());
                    }
                    let mut before: Vec<String> = Vec::new();
                    if *hn_i > 0 {
                        let mut j = *hn_i - 1;
                        loop {
                            if j < 64 && ((top_mask | unit_mask | global_query_zip_mask) & (1u64 << j)) != 0 {
                                break;
                            }
                            if is_zip_plus4_extension(&tokens, j) {
                                break;
                            }
                            before.push(tokens[j].clone());
                            if j == 0 || before.len() >= 5 {
                                break;
                            }
                            j -= 1;
                        }
                        before.reverse();
                    }
                    if after.iter().any(|t| t.len() >= 3 && t.chars().any(|c| c.is_alphabetic())) {
                        street_toks = after;
                    } else if before.iter().any(|t| t.len() >= 3 && t.chars().any(|c| c.is_alphabetic())) {
                        street_toks = before;
                    }
                    if !street_toks.is_empty() {
                        let q_dir = street_toks
                            .first()
                            .and_then(|t| canonical_dir_str(t))
                            .or_else(|| street_toks.last().and_then(|t| canonical_dir_str(t)));
                        let target_street = normalize_attribute(&street_toks.join(" "));
                        let target_phon = double_metaphone(&target_street);
                        let mut scored: Vec<RescuedStreet> = Vec::new();
                        for st in &shard_rescue_streets[si] {
                            let sn = normalize_attribute(&st.name);
                            let mut eff = score_local_street_rescue(&street_toks, &sn, q_dir);
                            if eff < 0.80 && street_toks.len() >= 2 {
                                let phon_ok = !target_phon.0.is_empty()
                                    && double_metaphone(&sn).0 == target_phon.0;
                                if phon_ok {
                                    let jw = jaro_winkler(&target_street, &sn);
                                    if jw >= 0.78 {
                                        eff = eff.max(0.84);
                                    }
                                }
                            }
                            if eff >= 0.80 {
                                let dist_pen = top_anchor
                                    .map(|(ala, alo)| {
                                        let d_km = haversine_meters(ala, alo, st.lat, st.lon) / 1000.0;
                                        if d_km > 8.0 { -0.15 } else { 0.03 / (1.0 + d_km / 2.0) }
                                    })
                                    .unwrap_or(0.0);
                                scored.push((st.clone(), hn_str.clone(), eff + dist_pen, top_anchor));
                            }
                        }
                        scored.sort_by(|a, b| b.2.total_cmp(&a.2));
                        scored.truncate(6);
                        let k = hn_sort_key(hn_str);
                        for (st, _, _, _) in &scored {
                            if st.flags & ENT_FLAG_HAS_ADDRS != 0 {
                                addr_lookups.insert((si, st.hilbert_id, k));
                            }
                        }
                        rescued_streets_by_shard[si] = scored;
                    }
                }
            }
        }
    }

    // Fetch `ADDR` blocks + local `ADMIN` blocks in parallel!
    let mut addr_by_street: HashMap<(usize, u32), Vec<TxgAddr>> = HashMap::new();
    let mut seen_addr_blocks: HashSet<(usize, u64)> = HashSet::new();
    for &(si, street_hid, hn_key) in &addr_lookups {
        let (sp, root) = &roots[si];
        let fences = root.find_addr_blocks(street_hid, Some(hn_key), 2);
        for af in fences {
            if !seen_addr_blocks.insert((si, af.block.offset)) {
                continue;
            }
            if let Some(rows) =
                cache.get_shard_addr_block(sp, root.compression, af.block, &mut missing)?
            {
                for a in rows {
                    addr_by_street
                        .entry((si, a.street_hilbert_id))
                        .or_default()
                        .push(a);
                }
            }
        }
    }

    // Collect local ADMIN blocks deterministically around the top interpretation entities!
    let mut admin_locals_by_shard: Vec<Vec<TxgAdmin>> = vec![Vec::new(); roots.len()];
    for (si, (sp, root)) in roots.iter().enumerate() {
        let mut probe_points: Vec<(f64, f64)> = Vec::new();
        for (_, per_amr_hids) in &shard_plans[si].interp_entities {
            for hids in per_amr_hids {
                for &hid in hids.iter().take(4) {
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
            if probe_points.len() >= 3 {
                break;
            }
        }
        let mut admin_fences: Vec<AdminFence> = Vec::new();
        for (la, lo) in probe_points {
            let fp = cover_point(la, lo, 2_000.0, 4);
            for &c in fp.cells() {
                let cid = CellId(c);
                for af in
                    root.find_admin_blocks_for_s2_range(cid.range_min().0, cid.range_max().0, 1)
                {
                    if admin_fences.len() < 3
                        && !admin_fences
                            .iter()
                            .any(|x| x.block.offset == af.block.offset)
                    {
                        admin_fences.push(af);
                    }
                }
            }
        }
        for af in admin_fences {
            if let Some(rows) =
                cache.get_shard_admin_block(sp, root.compression, af.block, &mut missing)?
            {
                admin_locals_by_shard[si].extend(rows);
            }
        }
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    // Stage 7: Score, resolve pooled rooftops/parcels/interpolations, enrich labels, and rank!
    let meaningful_count = count_meaningful_tokens(&tokens, unit_mask).max(1) as f64;
    let focus_pt = opts.focus_lat.zip(opts.focus_lon);
    let mut candidates: Vec<TxgHit> = Vec::new();

    for (si, plan) in shard_plans.iter().enumerate() {
        let (_, root) = &roots[si];
        let ent_map = &shard_entities[si];
        let amrs = &shard_attr_hits[si];
        let macros = &shard_macros[si];
        let locals = &admin_locals_by_shard[si];

        let query_zip_mask = global_query_zip_mask;

        for (interp, per_amr_hids) in &plan.interp_entities {
            let entities_per_amr: Vec<Vec<&TxgEntity>> = per_amr_hids
                .iter()
                .map(|hids| hids.iter().filter_map(|hid| ent_map.get(hid)).collect())
                .collect();
            let all_matched_ents: Vec<&TxgEntity> = entities_per_amr
                .iter()
                .flat_map(|g| g.iter().copied())
                .collect();
            if all_matched_ents.is_empty() {
                continue;
            }

            let (anchor_center, fine_unit_center) =
                compute_interp_anchor(interp, per_amr_hids, amrs, ent_map);
            let unmapped_hns = extract_unmapped_house_numbers(&tokens, interp.mask | unit_mask);

            let matched_toks: Vec<String> = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].row.norm.clone())
                .collect();
            let avg_text_score: f64 = interp
                .amr_indices
                .iter()
                .map(|&ai| amrs[ai].text_score)
                .sum::<f64>()
                / (interp.amr_indices.len().max(1) as f64);

            let non_broad_amrs = entities_per_amr
                .iter()
                .filter(|g| {
                    g.iter().any(|e| {
                        !matches!(e.layer, LAYER_COUNTRY | LAYER_REGION | LAYER_COUNTY)
                    })
                })
                .count();
            let base_cov_ratio = (interp.mask.count_ones() as f64) / meaningful_count;
            let dropped_zip_penalty = if query_zip_mask != 0
                && (interp.mask & query_zip_mask) == 0
                && (non_broad_amrs <= 1 || base_cov_ratio < 0.65)
            {
                2.8
            } else {
                0.0
            };
            let compactness = (1.0 / interp.focus_area_sr.max(1e-11).sqrt())
                .ln()
                .clamp(0.0, 12.0)
                / 12.0;

            let mut emitted_address = false;

            // 1. Address resolution across street AMR groups when adjacent house number(s) exist!
            if !unmapped_hns.is_empty() {
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    let amr = &amrs[amr_idx];
                    let (q_dir, dir_outside) =
                        extract_query_directional(&tokens, amr.start, amr.len);

                    // Group sibling street segments by normalized street name (retaining E/W/N/S!).
                    let mut buckets: BTreeMap<String, Vec<&TxgEntity>> = BTreeMap::new();
                    for &e in group {
                        if e.layer == LAYER_STREET {
                            buckets
                                .entry(normalize_attribute(&e.name))
                                .or_default()
                                .push(e);
                        }
                    }
                    if buckets.is_empty() {
                        continue;
                    }

                    let has_leading_hn = unmapped_hns.iter().any(|(idx, lh)| {
                        *idx < amr.start
                            && is_house_number_adjacent(&tokens, *idx, amr.start, amr.len)
                            && lh.len() <= 5
                            && (*idx >= 64 || (query_zip_mask & (1u64 << *idx)) == 0)
                    });

                    for (tok_idx, hn) in &unmapped_hns {
                        if !is_house_number_adjacent(&tokens, *tok_idx, amr.start, amr.len) {
                            continue;
                        }
                        if *tok_idx >= amr.start + amr.len
                            && *tok_idx < 64
                            && (query_zip_mask & (1u64 << *tok_idx)) != 0
                            && (has_leading_hn || hn.len() >= 5)
                        {
                            continue;
                        }
                        let (eff_hn, unit_extra) =
                            effective_housenumber_for_street(&tokens, *tok_idx, hn, amr.start);
                        let range_opt = parse_adjacent_house_range(&tokens, *tok_idx, amr.start);
                        let hn_cands = collect_street_hn_candidates(
                            &tokens,
                            *tok_idx,
                            hn,
                            amr.start,
                            interp.mask | unit_mask,
                        );
                        let mut extra_mask = if *tok_idx < 64 { 1u64 << *tok_idx } else { 0 };
                        if unit_extra > 0 && (*tok_idx + 1) < 64 {
                            extra_mask |= 1u64 << (*tok_idx + 1);
                        }
                        if let Some((_, _, end_idx)) = &range_opt {
                            if *end_idx < 64 {
                                extra_mask |= 1u64 << *end_idx;
                            }
                        }
                        if let Some((_, prev_idx)) = try_hyphenated_zone_prefix(
                            &tokens,
                            *tok_idx,
                            &eff_hn,
                            interp.mask | unit_mask,
                        ) {
                            if prev_idx < 64 {
                                extra_mask |= 1u64 << prev_idx;
                            }
                        }

                        for (street_norm, mut segs) in buckets.iter().map(|(k, v)| (k, v.clone())) {
                            if let Some((ala, alo)) = anchor_center {
                                segs.sort_by(|a, b| {
                                    haversine_meters(a.lat, a.lon, ala, alo)
                                        .total_cmp(&haversine_meters(b.lat, b.lon, ala, alo))
                                });
                            }
                            segs.truncate(16);

                            let street_dir = extract_street_directional(street_norm);
                            let dir_adj = directional_concordance_adjust(q_dir, street_dir);
                            let mut full_mask = interp.mask | extra_mask;
                            if dir_outside && q_dir.is_some() && q_dir == street_dir {
                                if amr.start > 0 && (amr.start - 1) < 64 {
                                    full_mask |= 1u64 << (amr.start - 1);
                                }
                                let end = amr.start + amr.len;
                                if end < tokens.len()
                                    && end < 64
                                    && canonical_dir_str(&tokens[end]) == street_dir
                                {
                                    full_mask |= 1u64 << end;
                                }
                            }

                            // Pool loaded ADDR rows across all sibling segments of this street!
                            let mut pooled_addrs: Vec<&TxgAddr> = Vec::new();
                            for st in &segs {
                                if let Some(list) = addr_by_street.get(&(si, st.hilbert_id)) {
                                    pooled_addrs.extend(list.iter());
                                }
                            }

                            let display_hn = range_opt
                                .as_ref()
                                .map(|(r, _, _)| r.as_str())
                                .unwrap_or(eff_hn.as_str());
                            let primary_st = segs[0];
                            let resolved = resolve_house_pooled(
                                &segs,
                                &hn_cands,
                                &pooled_addrs,
                                &query_postcodes,
                                anchor_center,
                                fine_unit_center,
                            );

                            let (lat, lon, match_level, layer_str, apn, addr_pc, addr_boost) =
                                match resolved {
                                    Some(HouseHit::Parcel(a)) => (
                                        a.lat,
                                        a.lon,
                                        "parcel",
                                        "parcel",
                                        if a.apn.is_empty() {
                                            None
                                        } else {
                                            Some(a.apn.clone())
                                        },
                                        if a.postcode.is_empty() {
                                            None
                                        } else {
                                            Some(a.postcode.clone())
                                        },
                                        3.8,
                                    ),
                                    Some(HouseHit::Rooftop(a)) => (
                                        a.lat,
                                        a.lon,
                                        "rooftop",
                                        "address",
                                        None,
                                        if a.postcode.is_empty() {
                                            None
                                        } else {
                                            Some(a.postcode.clone())
                                        },
                                        3.4,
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
                                    None => {
                                        let (slat, slon) = snap_street_to_anchor(
                                            &segs,
                                            anchor_center,
                                            fine_unit_center,
                                        );
                                        (slat, slon, "street", "street", None, None, 0.6)
                                    }
                                };

                            let (mut comps, locality_is_pip) = resolve_txg_admin_hierarchy_inner(
                                macros,
                                locals,
                                lat,
                                lon,
                                addr_pc.as_deref(),
                            );
                            if addr_pc.is_some() {
                                comps.postcode = addr_pc.clone();
                            }
                            enrich_components_from_matched_ex(
                                &mut comps,
                                &all_matched_ents,
                                locality_is_pip,
                                lat,
                                lon,
                            );
                            let pc_check = addr_pc
                                .as_deref()
                                .or(comps.postcode.as_deref())
                                .map(|pc| postcode_concordance(pc, &query_postcodes))
                                .unwrap_or(PostcodeConcordance::Unknown);
                            let pc_adj = match pc_check {
                                PostcodeConcordance::Exact => 1.6,
                                PostcodeConcordance::SamePrefix => -0.2,
                                PostcodeConcordance::Conflict => -2.6,
                                PostcodeConcordance::Unknown => 0.0,
                            };
                            // Fine unit postcode (~50-150 m accuracy, UK/CA/NL) guard: a distant
                            // rooftop/interpolation > 1.5 km away from the matched unit postcode
                            // belongs to another town (e.g. Santpoort-Zuid vs 2012ST Haarlem).
                            let fine_unit_pen = fine_unit_center
                                .map(|(fla, flo)| {
                                    let dm = haversine_meters(fla, flo, lat, lon);
                                    if dm > 1_500.0 {
                                        -4.2
                                    } else if dm <= 250.0 {
                                        1.2
                                    } else {
                                        0.0
                                    }
                                })
                                .unwrap_or(0.0);

                            let admin_agree_bonus: f64 = all_matched_ents
                                .iter()
                                .filter(|e| {
                                    matches!(
                                        e.layer,
                                        LAYER_COUNTRY..=LAYER_LOCALITY | LAYER_POSTALCODE
                                    )
                                })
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
                                    if agrees { 1.3 } else { 0.0 }
                                })
                                .sum::<f64>()
                                .min(2.6);

                            let anchor_bonus = anchor_center
                                .map(|(ala, alo)| {
                                    let d_km = haversine_meters(ala, alo, lat, lon) / 1000.0;
                                    1.8 / (1.0 + d_km / 2.5)
                                })
                                .unwrap_or(0.0);

                            comps.housenumber = Some(display_hn.to_string());
                            comps.street = Some(primary_st.name.clone());
                            comps.unit = unit_display.clone();

                            let covered = (full_mask.count_ones() as f64).min(meaningful_count);
                            let coverage = covered / meaningful_count;
                            let conflicting_toks: Vec<String> = tokens
                                .iter()
                                .enumerate()
                                .filter(|&(i, t)| {
                                    i < 64
                                        && ((full_mask | unit_mask) & (1u64 << i)) == 0
                                        && !is_zip_plus4_extension(&tokens, i)
                                        && !is_house_number_prefix(&tokens, i)
                                        && !texspace_text::is_stopword(t)
                                })
                                .map(|(_, t)| t.clone())
                                .collect();

                            let name = format!("{display_hn} {}", primary_st.name);
                            let label = format_address_label(&name, &comps);
                            let focus_bias = focus_proximity_bias(focus_pt, lat, lon);
                            let score = coverage * 5.2
                                + (interp.idf_sum / 14.0).min(2.5)
                                + compactness * 0.55
                                + primary_st.popularity() * 0.45
                                + addr_boost
                                + admin_agree_bonus
                                + anchor_bonus
                                + pc_adj
                                + fine_unit_pen
                                + dir_adj
                                + (avg_text_score - 1.0) * 1.5
                                + focus_bias
                                - dropped_zip_penalty
                                - (conflicting_toks.len() as f64) * 0.40;
                            let conf = (score / 12.8).clamp(0.15, 0.99);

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
                                housenumber: Some(display_hn.to_string()),
                                unit: unit_display.clone(),
                                apn,
                                postcode: comps.postcode.clone(),
                                highlights: Vec::new(),
                                matched_tokens: matched_toks.clone(),
                                conflicting_tokens: conflicting_toks,
                                components: Some(comps),
                            });
                            emitted_address = true;
                        }
                    }
                }
            }

            // 2. Non-address / POI / station / street / admin candidate emission.
            if !emitted_address {
                // Pick the most specific AMR group (highest specificity / rarest entity_count),
                // never letting a broad city/country AMR drown out a matched station/POI/street!
                let mut scored_ents: Vec<(&TxgEntity, f64)> = Vec::new();
                for (&amr_idx, group) in interp.amr_indices.iter().zip(entities_per_amr.iter()) {
                    let amr = &amrs[amr_idx];
                    let amr_norm = &amr.row.norm;
                    let amr_rarity = amr.row.idf();
                    for &e in group {
                        let en = normalize_attribute(&e.name);
                        let exact_name = if en == *amr_norm {
                            1.8
                        } else if en.starts_with(amr_norm.as_str()) {
                            0.8
                        } else {
                            0.0
                        };
                        let spec = (layer_specificity_rank(e.layer) as f64) * 0.35;
                        let fine_pc_boost =
                            if e.layer == LAYER_POSTALCODE && is_fine_unit_postcode(amr_norm) {
                                2.2
                            } else if e.layer == LAYER_POSTALCODE {
                                0.8
                            } else {
                                0.0
                            };
                        let anchor_b = anchor_center
                            .map(|(ala, alo)| {
                                let d_km = haversine_meters(ala, alo, e.lat, e.lon) / 1000.0;
                                1.4 / (1.0 + d_km / 3.0)
                            })
                            .unwrap_or(0.0);
                        let s = spec
                            + fine_pc_boost
                            + exact_name
                            + (amr_rarity / 8.0).min(1.6)
                            + (amr.len as f64).min(4.0) * 0.35
                            + e.popularity() * 1.1
                            + anchor_b;
                        scored_ents.push((e, s));
                    }
                }
                scored_ents.sort_by(|a, b| b.1.total_cmp(&a.1));
                for (primary, ent_bonus) in scored_ents.into_iter().take(3) {
                    let (lat, lon) = if primary.layer == LAYER_STREET {
                        snap_street_to_anchor(&[primary], anchor_center, fine_unit_center)
                    } else {
                        (primary.lat, primary.lon)
                    };
                    let (mut comps, locality_is_pip) =
                        resolve_txg_admin_hierarchy_inner(macros, locals, lat, lon, None);
                    enrich_components_from_matched_ex(
                        &mut comps,
                        &all_matched_ents,
                        locality_is_pip,
                        lat,
                        lon,
                    );
                    if primary.layer == LAYER_STREET {
                        comps.street = Some(primary.name.clone());
                    } else if primary.layer == LAYER_LOCALITY && comps.locality.is_none() {
                        comps.locality = Some(primary.name.clone());
                    } else if primary.layer == LAYER_POSTALCODE && comps.postcode.is_none() {
                        comps.postcode = Some(primary.name.clone());
                    }
                    let conflicting_toks: Vec<String> = tokens
                        .iter()
                        .enumerate()
                        .filter(|&(i, t)| {
                            i < 64
                                && ((interp.mask | unit_mask) & (1u64 << i)) == 0
                                && !is_zip_plus4_extension(&tokens, i)
                                && !is_house_number_prefix(&tokens, i)
                                && !texspace_text::is_stopword(t)
                        })
                        .map(|(_, t)| t.clone())
                        .collect();
                    let covered = (interp.mask.count_ones() as f64).min(meaningful_count);
                    let coverage = covered / meaningful_count;
                    let label = format_address_label(&primary.name, &comps);
                    let focus_bias = focus_proximity_bias(focus_pt, lat, lon);
                    let score = coverage * 5.2
                        + (interp.idf_sum / 14.0).min(2.5)
                        + compactness * 0.5
                        + (ent_bonus * 0.45)
                        + (avg_text_score - 1.0) * 1.5
                        + focus_bias
                        - dropped_zip_penalty
                        - (conflicting_toks.len() as f64) * 0.40;
                    let conf = (score / 11.0).clamp(0.12, 0.96);
                    candidates.push(TxgHit {
                        label,
                        name: primary.name.clone(),
                        lat,
                        lon,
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
                        matched_tokens: matched_toks.clone(),
                        conflicting_tokens: conflicting_toks,
                        components: Some(comps),
                    });
                }
            }
        }

        // Also add any locally rescued fuzzy street hits!
        for (st, hn, sim, rescue_anchor) in &rescued_streets_by_shard[si] {
            let addrs: Vec<&TxgAddr> = addr_by_street
                .get(&(si, st.hilbert_id))
                .map(|v| v.iter().collect())
                .unwrap_or_default();
            let hn_cands = vec![hn.clone()];
            let resolved =
                resolve_house_pooled(&[st], &hn_cands, &addrs, &query_postcodes, *rescue_anchor, None);
            let (lat, lon, match_level, layer_str, apn, addr_pc, addr_boost) = match resolved {
                Some(HouseHit::Parcel(a)) => (
                    a.lat,
                    a.lon,
                    "parcel",
                    "parcel",
                    if a.apn.is_empty() {
                        None
                    } else {
                        Some(a.apn.clone())
                    },
                    if a.postcode.is_empty() {
                        None
                    } else {
                        Some(a.postcode.clone())
                    },
                    3.8,
                ),
                Some(HouseHit::Rooftop(a)) => (
                    a.lat,
                    a.lon,
                    "rooftop",
                    "address",
                    None,
                    if a.postcode.is_empty() {
                        None
                    } else {
                        Some(a.postcode.clone())
                    },
                    3.4,
                ),
                Some(HouseHit::Interpolated { lat, lon, postcode }) => {
                    (lat, lon, "interpolated", "address", None, postcode, 1.9)
                }
                None => (st.lat, st.lon, "street", "street", None, None, 0.4),
            };
            let mut comps = resolve_txg_admin_hierarchy(macros, locals, lat, lon);
            if addr_pc.is_some() {
                comps.postcode = addr_pc.clone();
            }
            let pc_adj = match addr_pc
                .as_deref()
                .or(comps.postcode.as_deref())
                .map(|pc| postcode_concordance(pc, &query_postcodes))
                .unwrap_or(PostcodeConcordance::Unknown)
            {
                PostcodeConcordance::Exact => 1.6,
                PostcodeConcordance::SamePrefix => -0.2,
                PostcodeConcordance::Conflict => -2.4,
                PostcodeConcordance::Unknown => 0.0,
            };
            comps.housenumber = Some(hn.clone());
            comps.street = Some(st.name.clone());
            comps.unit = unit_display.clone();
            let name = format!("{hn} {}", st.name);
            let label = format_address_label(&name, &comps);
            let anchor_b = rescue_anchor
                .map(|(ala, alo)| {
                    let d_km = haversine_meters(ala, alo, lat, lon) / 1000.0;
                    1.6 / (1.0 + d_km / 2.5)
                })
                .unwrap_or(0.0);
            let score = 5.2
                + sim * 3.0
                + addr_boost
                + pc_adj
                + anchor_b
                + focus_proximity_bias(focus_pt, lat, lon);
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
                housenumber: Some(hn.clone()),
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

/// Pre-warm `router.txg` root (and optionally the regional shard root + `ADMIN_MACRO` for `(lat, lon)`)
/// on page load or map mount so the user's very first query runs in 1–4 RTTs instead of 6–7!
pub fn step_prefetch(
    target: &TxgTarget,
    cache: &mut TxgCache,
    lat: Option<f64>,
    lon: Option<f64>,
) -> Result<Step<TxgPrefetchResponse>> {
    let mut missing: Vec<RangeReq> = Vec::new();
    match target {
        TxgTarget::SingleShard { shard_path } => {
            let Some(root) = cache.ensure_shard(shard_path, None, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_block(
                shard_path,
                root.compression,
                root.macro_admin_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: false,
                shard_id: Some(root.shard_id),
                shard_path: Some(shard_path.clone()),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
        TxgTarget::Routed { router_path } => {
            let Some(router) = cache.ensure_router(router_path, &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some((la, lo)) = lat.zip(lon) else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let Some(sd) = pick_shard_for_point(&router.shards, la, lo) else {
                return Ok(Step::Done(TxgPrefetchResponse {
                    router_loaded: true,
                    shard_id: None,
                    shard_path: None,
                    macro_admins_loaded: 0,
                    range_stats: cache.take_query_stats(),
                }));
            };
            let sp = sd.rel_path.clone();
            let Some(root) = cache.ensure_shard(&sp, Some(sd.shard_root_end), &mut missing)? else {
                return Ok(Step::NeedRanges(missing));
            };
            let Some(macros) = cache.get_shard_admin_block(
                &sp,
                root.compression,
                root.macro_admin_block,
                &mut missing,
            )?
            else {
                return Ok(Step::NeedRanges(missing));
            };
            Ok(Step::Done(TxgPrefetchResponse {
                router_loaded: true,
                shard_id: Some(root.shard_id),
                shard_path: Some(sp),
                macro_admins_loaded: macros.len(),
                range_stats: cache.take_query_stats(),
            }))
        }
    }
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

    let mut derived_focus_pt = focus_pt;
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
                // Route via prefix lookup in `router.txg` — when trailing city/region prefix
                // (`ctx_prefix`, e.g. `"san f"` or `"san fran"`) is present, intersect with
                // `router.txg` admin prefix blocks ranked by population so unfocused checkout
                // autocomplete (`"4865 Mission St San F"`) jumps directly to the right metro shard!
                let mut bm = 0u128;
                for f in find_str_prefix_fences(&router.attr_fences, &street_prefix, 2) {
                    if let Some(rows) = cache.get_router_attr_block(
                        router_path,
                        router.compression,
                        f.block,
                        &mut missing,
                    )? {
                        for r in rows {
                            if r.attr_norm.starts_with(&street_prefix) {
                                bm |= r.shard_mask;
                            }
                        }
                    }
                }
                let mut admin_matches: Vec<RouterAdminRow> = Vec::new();
                if let Some(ref ctx) = ctx_prefix {
                    if ctx.len() >= 2 {
                        for f in router.find_admin_prefix_blocks(ctx, 2) {
                            if let Some(rows) = cache.get_router_admin_block(
                                router_path,
                                router.compression,
                                f.block,
                                &mut missing,
                            )? {
                                for r in rows {
                                    if r.name_norm.starts_with(ctx.as_str()) {
                                        admin_matches.push(r);
                                    }
                                }
                            }
                        }
                    }
                }
                if !missing.is_empty() {
                    return Ok(Step::NeedRanges(missing));
                }
                let chosen_idx = if !admin_matches.is_empty() {
                    admin_matches.sort_by(|a, b| {
                        let a_in = bm == 0 || ((bm >> (a.shard_idx as u32).min(127)) & 1) != 0;
                        let b_in = bm == 0 || ((bm >> (b.shard_idx as u32).min(127)) & 1) != 0;
                        b_in.cmp(&a_in)
                            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
                            .then_with(|| a.name_norm.len().cmp(&b.name_norm.len()))
                    });
                    let best = &admin_matches[0];
                    derived_focus_pt = Some((best.lat, best.lon));
                    best.shard_idx as usize
                } else if bm != 0 {
                    bm.trailing_zeros() as usize
                } else {
                    0
                };
                let Some(sd) = router.shards.get(chosen_idx) else {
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
    let focus_pt = derived_focus_pt;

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
    start: usize,
    len: usize,
    mask: u64,
    raw_norm: String,
    /// `(lookup_norm, text_score, is_exact, is_coemit)`
    lookups: Vec<(String, f64, bool, bool)>,
}

#[derive(Clone, Debug)]
struct MatchedAmr {
    start: usize,
    len: usize,
    mask: u64,
    text_score: f64,
    exact: bool,
    row: AttrRow,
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
    interp_entities: Vec<(Interp, Vec<Vec<u32>>)>,
    entity_ids: Vec<u32>,
    rescue_s2_cells: Vec<u64>,
}

fn build_query_spans(tokens: &[String], unit_mask: u64, paren_mask: u64) -> Vec<SpanCandidate> {
    let subseqs = enumerate_subsequences_with_paren(tokens, 8, unit_mask, paren_mask);
    let mut out = Vec::with_capacity(subseqs.len());
    for sub in subseqs {
        if sub.text.len() < 2 {
            continue;
        }
        let mut lookups: Vec<(String, f64, bool, bool)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut push_lk = |norm: String, score: f64, exact: bool, coemit: bool| {
            if norm.len() >= 2 && seen.insert(norm.clone()) {
                lookups.push((norm, score, exact, coemit));
            }
        };

        // 1. Verbatim exact subsequence.
        push_lk(sub.text.clone(), 1.0, true, false);

        // 2. Co-emitted structural street aliases (directional swaps, Romance article drops,
        //    North American highways + NB/SB/EB/WB/SVRD frontage roads, Germanic decompounding).
        //    Keep synthetic divided-highway `eastbound`/`westbound`/`northbound`/`southbound`
        //    aliases below the base highway score when the query did NOT specify `nb`/`sb`/`eb`/`wb`,
        //    so `5145 N FM 620` prefers `North Farm to Market 620` while still resolving
        //    `11300 E US 290 Hwy` -> `East United States Highway 290 Westbound`!
        let query_has_bound = sub.text.split_whitespace().any(|t| {
            matches!(
                t,
                "nb" | "sb" | "eb" | "wb" | "northbound" | "southbound" | "eastbound" | "westbound"
            )
        });
        if sub.len >= 2 {
            for alias in street_coemit_aliases(&sub.text)
                .into_iter()
                .chain(decompound_street_variants(&sub.text))
            {
                let is_synthetic_bound = !query_has_bound
                    && (alias.ends_with(" eastbound")
                        || alias.ends_with(" westbound")
                        || alias.ends_with(" northbound")
                        || alias.ends_with(" southbound"));
                if is_synthetic_bound {
                    push_lk(alias, 0.94, false, true);
                } else {
                    push_lk(alias, 0.99, true, true);
                }
            }
        } else {
            for alias in decompound_street_variants(&sub.text) {
                push_lk(alias, 0.99, true, true);
            }
        }

        // 3. Compound variants (transit station aliases, Lithuanian/intl suffixes, merged/split
        //    compound names, Dutch `2012st` <-> `2012 st`).
        for cand in generate_compound_variants(&sub) {
            let coemit = cand.contains("bound")
                || cand.contains("service rd")
                || cand.contains("station");
            push_lk(cand, 0.96, false, coemit);
        }

        // 4. Fuzzy street-suffix canonicalization (`"fell streat"` -> `"fell st"`).
        if let Some(fixed) = fuzzy_canonicalize_suffix_subseq(&sub.text) {
            push_lk(fixed, 0.94, false, false);
        }

        // 5. Stripped directional prefix fallback (`"n mission st"` -> `"mission st"`).
        if let Some(stripped) = strip_directional_affix(&sub.text) {
            push_lk(stripped, 0.92, false, false);
        }

        // 6. Non-Latin romanization variants.
        if !sub.text.is_ascii() {
            for rom in romanize_to_latin_variants(&sub.text) {
                let rn = normalize_attribute(&rom);
                push_lk(rn, 0.95, false, true);
            }
        }

        out.push(SpanCandidate {
            start: sub.start,
            len: sub.len,
            mask: sub.mask,
            raw_norm: sub.text,
            lookups,
        });
    }
    out
}

type RoutedShardList = Vec<(String, Option<u32>)>;

fn route_query_shards(
    router_path: &str,
    router: &RouterRoot,
    cache: &mut TxgCache,
    tokens: &[String],
    spans: &[SpanCandidate],
    focus_pt: Option<(f64, f64)>,
    missing: &mut Vec<RangeReq>,
) -> Result<Option<RoutedShardList>> {
    let has_following_street_affix = tokens
        .iter()
        .skip(1)
        .take(4)
        .any(|t| is_bare_street_affix(t));
    let is_skipped_leading_num = |sc: &SpanCandidate| -> bool {
        sc.len == 1
            && sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
            && (sc.raw_norm.len() <= 3
                || (sc.raw_norm.len() == 4 && sc.start == 0 && has_following_street_affix))
    };
    let is_admin_prominence_span = |sc: &SpanCandidate| -> bool {
        (1..=3).contains(&sc.len)
            && sc.raw_norm.len() >= 2
            && !sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
            && !sc
                .raw_norm
                .split_whitespace()
                .last()
                .is_some_and(is_bare_street_affix)
            && !matches!(
                sc.raw_norm.as_str(),
                "of" | "the" | "and" | "in" | "at" | "to" | "for" | "on" | "de" | "la" | "el"
                    | "le" | "du" | "van" | "von"
            )
    };

    let mut needed: Vec<BlockRef> = Vec::new();
    let mut needed_admin: Vec<BlockRef> = Vec::new();
    for sc in spans {
        if is_skipped_leading_num(sc) {
            continue;
        }
        if is_polish_postcode_pl_tail(tokens, sc.start, sc.len) {
            continue;
        }
        if sc.start > 0 && is_generic_facility_phrase(&sc.raw_norm) {
            continue;
        }
        // In router.txg, only look up primary verbatim + structural exact/co-emit aliases
        // (avoids fetching noisy stripped-directional / fuzzy-suffix blocks from the global router).
        for (lk, score, is_exact, is_coemit) in &sc.lookups {
            if !*is_exact && !*is_coemit && *score < 0.95 {
                continue;
            }
            if let Some(f) = router.find_attr_block(lk) {
                if !needed.contains(&f.block) {
                    needed.push(f.block);
                }
            }
        }
        // Piggyback `router.txg` global ADMIN prominence blocks in the exact same parallel RTT
        // so major cities (`Palo Alto, CA`) beat minor homonyms (`Palo Alto, TX / MX`) without
        // needing a focus point or extra round-trips!
        if is_admin_prominence_span(sc) {
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if !needed_admin.contains(&f.block) {
                    needed_admin.push(f.block);
                }
            }
        }
    }
    let mut block_map: HashMap<u64, Vec<AttrShardRow>> = HashMap::new();
    for bref in needed {
        if let Some(rows) =
            cache.get_router_attr_block(router_path, router.compression, bref, missing)?
        {
            block_map.insert(bref.offset, rows);
        }
    }
    let mut admin_block_map: HashMap<u64, Vec<RouterAdminRow>> = HashMap::new();
    for bref in needed_admin {
        if let Some(rows) =
            cache.get_router_admin_block(router_path, router.compression, bref, missing)?
        {
            admin_block_map.insert(bref.offset, rows);
        }
    }
    if !missing.is_empty() {
        return Ok(None);
    }

    let lookup_mask = |key: &str| -> Option<u128> {
        let f = router.find_attr_block(key)?;
        let rows = block_map.get(&f.block.offset)?;
        let idx = rows.binary_search_by(|r| r.attr_norm.as_str().cmp(key)).ok()?;
        Some(rows[idx].shard_mask)
    };

    // Identify tokens covered by a matched 2-token street phrase (`"baker st"`) so incidental
    // 1-token town collisions (`"baker"`) are down-weighted.
    let mut street_phrase_mask = 0u64;
    for sc in spans {
        if sc.len != 2 {
            continue;
        }
        let ends_street = sc
            .raw_norm
            .split_whitespace()
            .last()
            .is_some_and(is_bare_street_affix);
        if !ends_street {
            continue;
        }
        if sc.lookups.iter().any(|(lk, _, _, _)| lookup_mask(lk).is_some()) {
            street_phrase_mask |= sc.mask;
        }
    }

    let n = router.shards.len();
    let mut shard_masks: Vec<u64> = vec![0u64; n];
    let mut shard_weight: Vec<f64> = vec![0.0; n];
    let mut shard_has_postal: Vec<bool> = vec![false; n];

    for sc in spans {
        if is_skipped_leading_num(sc) {
            continue;
        }
        if is_polish_postcode_pl_tail(tokens, sc.start, sc.len) {
            continue;
        }
        if sc.start > 0 && is_generic_facility_phrase(&sc.raw_norm) {
            continue;
        }
        if sc.len == 1
            && matches!(sc.raw_norm.as_str(), "no" | "nr" | "us")
            && tokens.get(sc.start + 1).is_some_and(|t| {
                !t.is_empty() && t.len() <= 3 && t.bytes().all(|b| b.is_ascii_digit())
            })
        {
            continue;
        }
        if sc.len == 1 && is_zip_plus4_extension(tokens, sc.start) {
            continue;
        }

        let is_postal_sub = (sc.len == 1
            && (is_international_postal_token(&sc.raw_norm)
                || (sc.raw_norm.len() == 4
                    && sc.raw_norm.bytes().all(|b| b.is_ascii_digit())
                    && sc.start > 0)))
            || (sc.len == 2
                && sc.raw_norm.len() >= 6
                && sc
                    .raw_norm
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sc.raw_norm.bytes().any(|b| b.is_ascii_digit())
                && is_international_postal_token(&sc.raw_norm.replace(' ', "")));

        let Some(sm) = sc.lookups.iter().find_map(|(lk, _, _, _)| lookup_mask(lk)) else {
            continue;
        };
        let shard_cnt = sm.count_ones().max(1) as f64;
        let subspan_factor = if sc.len == 1 && (sc.mask & street_phrase_mask) == sc.mask {
            0.15
        } else {
            1.0
        };
        let base_w = (sc.len as f64).min(2.0) / shard_cnt;
        let weight = if is_postal_sub {
            base_w.max(0.55) * subspan_factor
        } else {
            base_w * subspan_factor
        };

        let mut m = sm;
        while m != 0 {
            let bit = m.trailing_zeros() as usize;
            if bit < n {
                shard_masks[bit] |= sc.mask;
                shard_weight[bit] += weight;
                if is_postal_sub {
                    shard_has_postal[bit] = true;
                }
            }
            m &= m - 1;
        }

        // Global admin prominence tiebreak from `router.txg` `ADMIN` rows (mirrors SQLite Router v3
        // `top_shards` prominence weighting): only fires when `pop_q8` genuinely differentiates shards
        // (never on uniform country-wide ties like `"united states"` across 52 US shards).
        if shard_cnt > 1.0 && is_admin_prominence_span(sc) {
            let mut best_by_shard: HashMap<usize, (u8, u8)> = HashMap::new();
            for f in router.find_admin_prefix_blocks(&sc.raw_norm, 2) {
                if let Some(rows) = admin_block_map.get(&f.block.offset) {
                    for r in rows {
                        if r.name_norm == sc.raw_norm {
                            let sid = r.shard_idx as usize;
                            if sid < n && (sm & (1u128 << sid)) != 0 {
                                best_by_shard
                                    .entry(sid)
                                    .and_modify(|e| {
                                        if r.pop_q8 > e.0 || (r.pop_q8 == e.0 && r.layer < e.1) {
                                            *e = (r.pop_q8, r.layer);
                                        }
                                    })
                                    .or_insert((r.pop_q8, r.layer));
                            }
                        }
                    }
                }
            }
            if !best_by_shard.is_empty() {
                let mut top: Vec<(usize, u8, u8)> = best_by_shard
                    .into_iter()
                    .map(|(sid, (pop, lyr))| (sid, pop, lyr))
                    .collect();
                top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
                let total_admin_shards = top.len();
                top.truncate(6);
                let top_pop = top[0].1;
                let low_pop = top.last().map(|t| t.1).unwrap_or(0);
                let uniform_country_tie =
                    total_admin_shards > 8 && top_pop <= low_pop.saturating_add(6);
                let has_contrast = !uniform_country_tie
                    && (shard_cnt <= 6.0
                        || top_pop > low_pop.saturating_add(6)
                        || total_admin_shards < shard_cnt as usize);
                if has_contrast {
                    for (sid, pop_u8, layer) in top {
                        let p = (pop_u8 as f64) / 255.0;
                        let layer_mult = if layer <= 3 { 1.0 } else { 0.45 };
                        shard_weight[sid] += p * p * 1.80 * layer_mult * subspan_factor;
                    }
                }
            }
        }
    }

    // Co-occurrence boost: a shard matching BOTH a postal code AND >= 1 other token gets +1.25.
    for i in 0..n {
        if shard_has_postal[i] && shard_masks[i].count_ones() >= 2 {
            shard_weight[i] += 1.25;
        }
    }

    let mut ranked: Vec<(usize, u32, f64)> = (0..n)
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
    // Rank by weighted score + coverage together so a single lucky noisy POI on another continent
    // cannot beat a shard with matching postcode + city + country!
    ranked.sort_by(|a, b| {
        let sa = (a.1 as f64) * 1.15 + a.2;
        let sb = (b.1 as f64) * 1.15 + b.2;
        sb.total_cmp(&sa).then_with(|| b.1.cmp(&a.1))
    });

    let take_n = if ranked.len() >= 2
        && ranked[0].1 > ranked[1].1
        && ranked[0].2 >= ranked[1].2
    {
        1
    } else if ranked.len() >= 3
        && ranked[2].1 >= ranked[0].1
        && ((ranked[0].1 as f64) * 1.15 + ranked[0].2)
            - ((ranked[2].1 as f64) * 1.15 + ranked[2].2)
            < 0.35
    {
        3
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

fn run_texspace_dfs(amrs: &[MatchedAmr], max_results: usize) -> Vec<Interp> {
    if amrs.is_empty() {
        return Vec::new();
    }
    // Keep up to top 3 AMRs per distinct token mask so single-token postcodes/cities are NEVER
    // crowded out by 20 overlapping multi-token street aliases!
    let mut by_mask: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (idx, amr) in amrs.iter().enumerate() {
        by_mask.entry(amr.mask).or_default().push(idx);
    }
    let mut order: Vec<usize> = Vec::new();
    for mut group in by_mask.into_values() {
        group.sort_by(|&a, &b| {
            amrs[b]
                .exact
                .cmp(&amrs[a].exact)
                .then_with(|| amrs[b].text_score.total_cmp(&amrs[a].text_score))
                .then_with(|| amrs[b].row.idf_q8.cmp(&amrs[a].row.idf_q8))
        });
        group.truncate(4);
        order.extend(group);
    }
    order.sort_by(|&a, &b| {
        amrs[b]
            .len
            .cmp(&amrs[a].len)
            .then_with(|| amrs[b].exact.cmp(&amrs[a].exact))
            .then_with(|| amrs[b].row.idf_q8.cmp(&amrs[a].row.idf_q8))
    });
    order.truncate(48);

    let mut out: Vec<Interp> = Vec::new();
    let mut states = 0usize;
    let max_states = 1_500usize;

    #[allow(clippy::too_many_arguments)]
    fn dfs(
        pos: usize,
        order: &[usize],
        amrs: &[MatchedAmr],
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
        if cur_indices.len() >= 6 {
            return;
        }
        for k in pos..order.len() {
            if *states >= max_states {
                break;
            }
            let ai = order[k];
            let amr = &amrs[ai];
            if (cur_mask & amr.mask) != 0 {
                continue;
            }
            *states += 1;
            let next_fp = match cur_focus {
                None => amr.row.footprint.clone(),
                Some(fp) => {
                    let inter = fp.intersect(&amr.row.footprint);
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
                cur_mask | amr.mask,
                cur_idf + amr.row.idf() * amr.text_score,
                Some(&next_fp),
                states,
                max_states,
                out,
            );
            cur_indices.pop();
        }
    }

    let mut cur = Vec::new();
    dfs(
        0,
        &order,
        amrs,
        &mut cur,
        0,
        0.0,
        None,
        &mut states,
        max_states,
        &mut out,
    );

    out.sort_by(|a, b| {
        b.mask
            .count_ones()
            .cmp(&a.mask.count_ones())
            .then_with(|| b.idf_sum.total_cmp(&a.idf_sum))
            .then_with(|| a.focus_area_sr.total_cmp(&b.focus_area_sr))
    });
    // Keep at most 2 distinct interpretations per identical token bitmask so diverse street aliases
    // and postcode/commune combinations all survive into Stage 4!
    let mut mask_counts: HashMap<u64, usize> = HashMap::new();
    let mut deduped: Vec<Interp> = Vec::with_capacity(max_results);
    for interp in out {
        let cnt = mask_counts.entry(interp.mask).or_insert(0);
        if *cnt < 2 {
            *cnt += 1;
            deduped.push(interp);
            if deduped.len() >= max_results {
                break;
            }
        }
    }
    deduped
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
    ranges
        .iter()
        .any(|&(rmin, rmax)| cmin <= rmax && cmax >= rmin)
}

#[inline]
fn block_overlaps_ranges(first: u64, last: u64, ranges: &[(u64, u64)]) -> bool {
    let fmin = CellId(first).range_min().0;
    let lmax = CellId(last).range_max().0;
    ranges
        .iter()
        .any(|&(rmin, rmax)| fmin <= rmax && lmax >= rmin)
}

type InterpAnchors = (Option<(f64, f64)>, Option<(f64, f64)>);

/// Narrowest administrative container anchor for spatial tiebreaking inside an interpretation.
/// Returns `(anchor_center, fine_unit_postcode_center)`.
/// Fine unit postcodes (UK/CA/NL ~50-150 m) outrank all broader admin layers!
fn compute_interp_anchor(
    interp: &Interp,
    per_amr_hids: &[Vec<u32>],
    amrs: &[MatchedAmr],
    ent_map: &HashMap<u32, TxgEntity>,
) -> InterpAnchors {
    let mut best: Option<(u8, f64, (f64, f64))> = None;
    let mut fine_unit_pt: Option<(f64, f64)> = None;
    for (&amr_idx, hids) in interp.amr_indices.iter().zip(per_amr_hids.iter()) {
        let amr = &amrs[amr_idx];
        if attr_has_street_suffix(&amr.row.norm) {
            continue;
        }
        let area_sr = amr.row.footprint.area_steradians().max(1e-11);
        let is_fine_pc = is_fine_unit_postcode(&amr.row.norm) || (area_sr > 0.0 && area_sr < 4.0e-9);
        let group_has_loc = hids.iter().filter_map(|id| ent_map.get(id)).any(|e| {
            matches!(e.layer, LAYER_LOCALITY | LAYER_MACROHOOD)
        });
        for e in hids.iter().filter_map(|id| ent_map.get(id)) {
            if e.layer == LAYER_POSTALCODE && is_fine_pc && fine_unit_pt.is_none() {
                fine_unit_pt = Some((e.lat, e.lon));
            }
            let rank = match e.layer {
                LAYER_POSTALCODE if is_fine_pc => 6,
                LAYER_LOCALITY if e.popularity() < 0.72 && area_sr < 5.0e-6 => 5,
                LAYER_POSTALCODE => 4,
                LAYER_NEIGHBOURHOOD if !group_has_loc => 3,
                LAYER_MACROHOOD => 2,
                LAYER_LOCALITY => 1,
                _ => 0,
            };
            if rank == 0 {
                continue;
            }
            let pop = e.popularity();
            let better = match best {
                None => true,
                Some((br, bp, _)) => rank > br || (rank == br && pop > bp),
            };
            if better {
                best = Some((rank, pop, (e.lat, e.lon)));
            }
        }
    }
    let anchor = best
        .map(|(_, _, pt)| pt)
        .or_else(|| interp.focus.approx_center());
    (anchor, fine_unit_pt)
}

fn collect_street_hn_candidates(
    tokens: &[String],
    tok_idx: usize,
    hn: &str,
    street_start: usize,
    covered_mask: u64,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_u = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let (eff_hn, _) = effective_housenumber_for_street(tokens, tok_idx, hn, street_start);
    if let Some((range_hn, end_hn, end_idx)) =
        parse_adjacent_house_range(tokens, tok_idx, street_start)
    {
        let a_str = tokens[tok_idx].as_str();
        let b_str = tokens[end_idx].as_str();
        let n1: u32 = a_str.parse().unwrap_or(0);
        let n2: u32 = b_str.parse().unwrap_or(0);
        let is_short_same_parity =
            a_str.len() == 1 && b_str.len() <= 2 && n2 > n1 && (n1 % 2 == n2 % 2);
        let prefers_block_lot = (a_str.len() >= 2 || b_str.len() >= 3)
            && (b_str.starts_with('0') || n2 <= n1 || (n1 % 2 != n2 % 2));
        push_u(range_hn);
        if !is_short_same_parity && a_str.len() <= 3 && (2..=4).contains(&b_str.len()) {
            let joined = format!("{a_str}{b_str}");
            if prefers_block_lot {
                push_u(joined);
                push_u(eff_hn.clone());
                push_u(end_hn);
            } else {
                push_u(eff_hn.clone());
                push_u(end_hn);
                push_u(joined);
            }
        } else {
            push_u(eff_hn.clone());
            push_u(end_hn);
        }
    } else if let Some((zone_hn, _)) =
        try_hyphenated_zone_prefix(tokens, tok_idx, &eff_hn, covered_mask)
    {
        push_u(zone_hn);
        push_u(eff_hn);
    } else {
        push_u(eff_hn);
    }
    out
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

/// Pool exact/interpolated address resolution across all sibling segments of a street name,
/// preferring postcode-concordant rooftops closest to `anchor_center`!
fn resolve_house_pooled<'a>(
    segs: &[&TxgEntity],
    hn_cands: &[String],
    addrs: &[&'a TxgAddr],
    query_postcodes: &[String],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> Option<HouseHit<'a>> {
    let dist_to_anchor = |lat: f64, lon: f64| -> f64 {
        anchor_center
            .map(|(ala, alo)| haversine_meters(ala, alo, lat, lon))
            .unwrap_or(0.0)
    };

    // 1. Exact parcel / rooftop match across candidate house numbers (range, block-lot, primary).
    // IMPORTANT: Hyphenated building ranges (`"2-40"`, `"7-9"`) MUST match verbatim (NEVER strip
    // `-` via `normalize_housenumber`, which would turn `"2-40"` into `"240"` or `"7-9"` into `"79"`!).
    // Candidate priority `ci` (exact `"2-40"` > start `"2"` > end `"40"`) takes precedence over
    // distance within the same postcode tier.
    let mut best_exact: Option<(u8, usize, f64, &'a TxgAddr)> = None;
    for (ci, cand) in hn_cands.iter().enumerate() {
        let is_hyphen_range = cand.contains('-');
        let hn_norm = if is_hyphen_range {
            cand.trim().to_ascii_lowercase()
        } else {
            normalize_housenumber(cand)
        };
        for &a in addrs {
            let matched = if is_hyphen_range {
                a.housenumber.trim().eq_ignore_ascii_case(&hn_norm)
            } else {
                normalize_housenumber(&a.housenumber) == hn_norm
            };
            if !matched {
                continue;
            }
            let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
            let pc_tier = match pc_conc {
                PostcodeConcordance::Exact => 0u8,
                PostcodeConcordance::Unknown => 1u8,
                PostcodeConcordance::SamePrefix => 2u8,
                PostcodeConcordance::Conflict => 3u8,
            };
            // Fine unit postcode (~50-150 m): demote rooftops > 1.5 km away from unit postcode.
            let unit_pen = fine_unit_center
                .filter(|&(fla, flo)| haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0)
                .map(|_| 4u8)
                .unwrap_or(0u8);
            let kind_tier = if a.is_parcel { 0u8 } else { 1u8 };
            let tier = (pc_tier + unit_pen) * 2 + kind_tier;
            let d = dist_to_anchor(a.lat, a.lon);
            let better = match best_exact {
                None => true,
                Some((bt, bci, bd, _)) => {
                    tier < bt || (tier == bt && (ci < bci || (ci == bci && d < bd)))
                }
            };
            if better {
                best_exact = Some((tier, ci, d, a));
            }
        }
    }
    // Accept non-conflicting exact rooftops immediately (`pc_tier <= 2` and within fine unit postcode).
    // If the ONLY exact rooftop actively conflicts with the query postcode (e.g. Paris 75001 vs
    // Saint-Ouen 93400, Brooklyn 11215 vs Manhattan 10014), try postcode-concordant interpolation
    // inside the requested postcode FIRST!
    if let Some((tier, _, _, exact)) = best_exact {
        if tier < 6 {
            return Some(if exact.is_parcel {
                HouseHit::Parcel(exact)
            } else {
                HouseHit::Rooftop(exact)
            });
        }
    }

    // 2. Numeric bracket interpolation between rooftop anchors on the pooled street!
    for cand in hn_cands {
        if cand.contains('-') {
            continue;
        }
        let hn_norm = normalize_housenumber(cand);
        let Ok(target_num) = hn_norm
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse::<i64>()
        else {
            continue;
        };

        for only_matching_pc in [true, false] {
            if only_matching_pc && query_postcodes.is_empty() {
                continue;
            }
            let mut below: Option<(i64, f64, &TxgAddr)> = None;
            let mut above: Option<(i64, f64, &TxgAddr)> = None;
            for &a in addrs {
                let pc_conc = postcode_concordance(&a.postcode, query_postcodes);
                if only_matching_pc && pc_conc != PostcodeConcordance::Exact {
                    continue;
                }
                if !only_matching_pc && pc_conc == PostcodeConcordance::Conflict {
                    continue;
                }
                if let Some((fla, flo)) = fine_unit_center {
                    if haversine_meters(fla, flo, a.lat, a.lon) > 1_500.0 {
                        continue;
                    }
                }
                let Ok(n) = a
                    .housenumber
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<i64>()
                else {
                    continue;
                };
                let da = dist_to_anchor(a.lat, a.lon);
                if n < target_num {
                    let better = below.is_none_or(|(bn, bd, _)| n > bn || (n == bn && da < bd));
                    if better {
                        below = Some((n, da, a));
                    }
                } else if n > target_num {
                    let better = above.is_none_or(|(an, ad, _)| n < an || (n == an && da < ad));
                    if better {
                        above = Some((n, da, a));
                    }
                }
            }
            if let (Some((bn, _, ba)), Some((an, _, aa))) = (below, above) {
                if an > bn
                    && (an - bn) <= 1_000
                    && haversine_meters(ba.lat, ba.lon, aa.lat, aa.lon) <= 2_500.0
                {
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
            let nearest = [below, above]
                .into_iter()
                .flatten()
                .min_by(|a, b| {
                    (a.0 - target_num)
                        .abs()
                        .cmp(&(b.0 - target_num).abs())
                        .then_with(|| a.1.total_cmp(&b.1))
                });
            if let Some((n, _, a)) = nearest {
                if (n - target_num).abs() <= 40 {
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
        }
    }

    // 3. Snap bare street polyline onto `fine_unit_center` / `anchor_center` when close (e.g.
    //    Manhattan `6th Ave` inside `10014`, Saint-Ouen `Rue Jean-Jacques Rousseau` inside `93400`),
    //    before falling back to a postcode-conflicting exact rooftop in another city!
    if !segs.is_empty() {
        let (lat, lon) = snap_street_to_anchor(segs, anchor_center, fine_unit_center);
        if anchor_center.is_none_or(|(ala, alo)| haversine_meters(ala, alo, lat, lon) <= 2_500.0) {
            return Some(HouseHit::Interpolated {
                lat,
                lon,
                postcode: None,
            });
        }
    }
    if let Some((_, _, _, exact)) = best_exact {
        return Some(if exact.is_parcel {
            HouseHit::Parcel(exact)
        } else {
            HouseHit::Rooftop(exact)
        });
    }
    if !segs.is_empty() {
        let (lat, lon) = snap_street_to_anchor(segs, anchor_center, fine_unit_center);
        return Some(HouseHit::Interpolated {
            lat,
            lon,
            postcode: None,
        });
    }
    None
}

fn snap_street_to_anchor(
    segs: &[&TxgEntity],
    anchor_center: Option<(f64, f64)>,
    fine_unit_center: Option<(f64, f64)>,
) -> (f64, f64) {
    let project_onto_segs = |ala: f64, alo: f64| -> Option<(f64, (f64, f64))> {
        let mut best: Option<(f64, (f64, f64))> = None;
        for st in segs {
            if st.polyline.len() >= 2 {
                let cos_lat = ala.to_radians().cos().abs().max(0.2);
                for w in st.polyline.windows(2) {
                    let (a_la, a_lo) = w[0];
                    let (b_la, b_lo) = w[1];
                    let dx = (b_lo - a_lo) * cos_lat;
                    let dy = b_la - a_la;
                    let denom = dx * dx + dy * dy;
                    let t = if denom > 1e-18 {
                        (((alo - a_lo) * cos_lat * dx + (ala - a_la) * dy) / denom).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let pla = a_la + t * (b_la - a_la);
                    let plo = a_lo + t * (b_lo - a_lo);
                    let d = haversine_meters(ala, alo, pla, plo);
                    if best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, (pla, plo)));
                    }
                }
            } else {
                let d = haversine_meters(ala, alo, st.lat, st.lon);
                if best.is_none_or(|(bd, _)| d < bd) {
                    best = Some((d, (st.lat, st.lon)));
                }
            }
        }
        best
    };

    // For fine unit postcodes (UK/CA/NL ~50-150 m): project onto street if within 150 m,
    // otherwise snap straight to the unit postcode centroid (within 5 km)!
    if let Some((fla, flo)) = fine_unit_center {
        if let Some((d, pt)) = project_onto_segs(fla, flo) {
            if d <= 150.0 {
                return pt;
            }
            if d <= 5_000.0 {
                return (fla, flo);
            }
        }
    }

    if let Some((ala, alo)) = anchor_center {
        if let Some((d, pt)) = project_onto_segs(ala, alo) {
            if d <= 5_000.0 {
                return pt;
            }
        }
    }
    let st = segs[0];
    if !st.polyline.is_empty() {
        st.polyline[st.polyline.len() / 2]
    } else {
        (st.lat, st.lon)
    }
}

fn resolve_house_on_street<'a>(
    street: &TxgEntity,
    hn: &str,
    addrs: &'a [TxgAddr],
) -> Option<HouseHit<'a>> {
    let refs: Vec<&'a TxgAddr> = addrs.iter().collect();
    let cands = vec![hn.to_string()];
    resolve_house_pooled(&[street], &cands, &refs, &[], None, None)
}

/// Boundary-respecting admin hierarchy resolver (exact PIP + 120m polygon exclusion +
/// consolidated city-county / city-state promotion + 400m point-only neighbourhood guard).
fn resolve_txg_admin_hierarchy(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
) -> TxgComponents {
    resolve_txg_admin_hierarchy_inner(macros, locals, lat, lon, None).0
}

fn resolve_txg_admin_hierarchy_inner(
    macros: &[TxgAdmin],
    locals: &[TxgAdmin],
    lat: f64,
    lon: f64,
    addr_postcode: Option<&str>,
) -> (TxgComponents, bool) {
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
    // polygon exclusion + simplified-boundary rescue + consolidated city-county/city-state promotion!
    // Tiers: 0 = exact PIP (smallest area), 1 = polygon sliver <= 120 m, 2 = simplified-polygon edge
    // <= 1.5 km (rescues 28-vertex city borders when NO polygon claims PIP!), 3 = point-only <= 20 km.
    let mut best_loc: Option<(u8, f64, &TxgAdmin)> = None; // (tier, metric, admin)
    let mut loc_fallbacks: Vec<(u8, f64, &TxgAdmin)> = Vec::new();
    for a in macros
        .iter()
        .chain(locals.iter())
        .filter(|a| a.layer == LAYER_LOCALITY)
    {
        let has_poly = a.geometry.is_some();
        let contains = a.geometry.as_ref().is_some_and(|g| geom_contains_point(g, lat, lon));
        let dist = haversine_meters(lat, lon, a.lat, a.lon);
        let (tier, metric) = if contains {
            let area = a
                .geometry
                .as_ref()
                .map(geom_bbox_area)
                .unwrap_or(f64::INFINITY);
            (0u8, area)
        } else if has_poly {
            let em = a
                .geometry
                .as_ref()
                .map(|g| point_to_poly_edge_m(lat, lon, g))
                .unwrap_or(f64::INFINITY);
            if em <= POLYGON_BORDER_TOLERANCE_M {
                (1u8, em)
            } else if em <= 1_500.0 {
                (2u8, em)
            } else {
                continue;
            }
        } else {
            if dist > 20_000.0 {
                continue;
            }
            (3u8, dist / (0.6 + a.popularity()))
        };
        if tier > 0 {
            loc_fallbacks.push((tier, metric, a));
        }
        let better = match best_loc {
            None => true,
            Some((pt, pm, _)) => tier < pt || (tier == pt && metric < pm),
        };
        if better {
            best_loc = Some((tier, metric, a));
        }
    }

    // PostalCode (exact PIP or closest <= 1.2 km so distant micro-postcodes never mislabel).
    let mut best_pc: Option<(bool, f64, &TxgAdmin)> = None;
    let addr_pc_norm = addr_postcode.map(normalize_attribute).filter(|s| !s.is_empty());
    let mut hinted_pc: Option<&TxgAdmin> = None;
    for a in locals.iter().filter(|a| a.layer == LAYER_POSTALCODE) {
        if hinted_pc.is_none()
            && addr_pc_norm
                .as_deref()
                .is_some_and(|want| normalize_attribute(&a.name) == want)
        {
            hinted_pc = Some(a);
        }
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

    let mut locality_is_pip = best_loc.is_some_and(|b| b.0 == 0);
    if !locality_is_pip {
        // Consolidated city-county (`County` area < 0.50 deg²) or city-state (`Region` area < 1.50 deg²).
        let encs = [
            county_pip.filter(|(a, _)| *a < 0.50),
            region_pip.filter(|(a, _)| *a < 1.50),
        ];
        for (area, enc) in encs.into_iter().flatten() {
            let en = normalize_attribute(&enc.name);
            if let Some(&(_, _, matched)) = loc_fallbacks.iter().find(|(t, _, l)| {
                *t == 3
                    && normalize_attribute(&l.name) == en
                    && enc.geometry.as_ref().is_some_and(|g| {
                        geom_contains_point(g, l.lat, l.lon)
                            || point_to_poly_edge_m(l.lat, l.lon, g) <= 500.0
                    })
            }) {
                best_loc = Some((0, area, matched));
                locality_is_pip = true;
                break;
            }
        }
        // Simplified-polygon border tiebreak via postalcode centroid PIP: when a point falls into
        // the narrow simplification gap between two 28-vertex city polygons (e.g. Palo Alto 94306
        // near Mountain View), prefer the nearby polygon (`t <= 2`) whose interior contains the
        // address's own postalcode centroid!
        if !locality_is_pip {
            if let Some(pc) = hinted_pc.or_else(|| best_pc.map(|(_, _, p)| p)) {
                let mut pc_loc: Option<(u8, f64, &TxgAdmin)> = None;
                for &(t, m, a) in &loc_fallbacks {
                    if t <= 2
                        && a.geometry
                            .as_ref()
                            .is_some_and(|g| geom_contains_point(g, pc.lat, pc.lon))
                        && pc_loc.is_none_or(|(pt, pm, _)| t < pt || (t == pt && m < pm))
                    {
                        pc_loc = Some((t, m, a));
                    }
                }
                if let Some(hit) = pc_loc {
                    best_loc = Some(hit);
                    locality_is_pip = true;
                }
            }
        }
        // Cross-county guard on non-PIP fallbacks (polygon slivers/near-poly <= 1.5 km always stay valid).
        if !locality_is_pip {
            if let Some((_, cty)) = county_pip {
                let mut best_in: Option<(u8, f64, &TxgAdmin)> = None;
                for &(t, m, a) in &loc_fallbacks {
                    let ok = t <= 2
                        || cty.geometry.as_ref().is_some_and(|g| geom_contains_point(g, a.lat, a.lon))
                        || (a.popularity() >= 0.85 && m <= 10_000.0);
                    if ok && best_in.is_none_or(|(pt, pm, _)| t < pt || (t == pt && m < pm)) {
                        best_in = Some((t, m, a));
                    }
                }
                if let Some(hit) = best_in {
                    best_loc = Some(hit);
                }
            }
        }
    }
    if let Some((_, _, a)) = best_loc {
        comps.locality = Some(a.name.clone());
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

    (comps, locality_is_pip)
}

fn enrich_components_from_matched_ex(
    comps: &mut TxgComponents,
    matched: &[&TxgEntity],
    locality_is_pip: bool,
    lat: f64,
    lon: f64,
) {
    for e in matched {
        match e.layer {
            LAYER_LOCALITY => {
                if comps.locality.is_none()
                    || (!locality_is_pip && haversine_meters(lat, lon, e.lat, e.lon) <= 10_000.0)
                {
                    comps.locality = Some(e.name.clone());
                }
            }
            LAYER_POSTALCODE if comps.postcode.is_none() => comps.postcode = Some(e.name.clone()),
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
        let pad_lat = 0.015;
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
