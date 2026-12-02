//! Session-scoped immutable byte-range & decoded-block cache + synchronous driver.

use std::collections::HashMap;

use anyhow::{Result, bail};

use crate::codec::*;
use crate::format::*;
use crate::layer::{
    DecodedLayerFeature, LAYER_INITIAL_PROBE_BYTES, LayerRoot, decode_feature_block,
    decode_layer_header, decode_layer_root,
};
use crate::overlay::{
    MountedOverlay, OVERLAY_HEADER_SIZE, OVERLAY_INITIAL_PROBE_BYTES, OverlayRoot, OverlaySite,
    OverlaySiteInput, OverlayTermRow, decode_overlay_header, decode_overlay_root,
    decode_overlay_site_block, decode_overlay_term_block, parse_overlay_geojson,
};
use crate::tz::{TzRoot, TZ_HEADER_SIZE, TZ_INITIAL_PROBE_BYTES, decode_tz_header, decode_tz_polygon, decode_tz_root};
use super::types::*;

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
    /// Decoded `tz.txg` roots keyed by path.
    tz_roots: HashMap<String, TzRoot>,
    /// Decoded `tz.txg` polygon blocks.
    tz_polys: HashMap<BlockKey, geo::Polygon<f64>>,
    /// Decoded `tz.txg` TZif rule blobs.
    tz_tzifs: HashMap<BlockKey, Vec<u8>>,
    /// Decoded `TXGL` polygon layer roots keyed by path.
    layer_roots: HashMap<String, LayerRoot>,
    /// Decoded `TXGL` polygon feature blocks.
    layer_features: HashMap<BlockKey, DecodedLayerFeature>,
    /// Mounted static `TXGO` private overlay archive paths / URLs.
    overlay_paths: Vec<String>,
    /// In-memory mounted private overlays (zero CLI / zero network RTTs).
    mounted_overlays: Vec<MountedOverlay>,
    /// Decoded `TXGO` overlay roots keyed by path.
    overlay_roots: HashMap<String, OverlayRoot>,
    /// Decoded `TXGO` overlay site blocks.
    overlay_site_blocks: HashMap<BlockKey, Vec<OverlaySite>>,
    /// Decoded `TXGO` overlay term blocks.
    overlay_term_blocks: HashMap<BlockKey, Vec<OverlayTermRow>>,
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

    pub(crate) fn merge_query_stats(&mut self, other: &RangeStats) {
        self.cur_stats.rtt_rounds += other.rtt_rounds;
        self.cur_stats.range_requests += other.range_requests;
        self.cur_stats.cache_hits += other.cache_hits;
        self.cur_stats.bytes_fetched += other.bytes_fetched;
    }

    pub fn cached_block_count(&self) -> usize {
        self.raw_ranges.len()
    }

    /// Register a static HTTP-Range `TXGO` private overlay archive path or URL.
    pub fn add_overlay_path(&mut self, path: impl Into<String>) {
        let p = path.into();
        if !p.is_empty() && !self.overlay_paths.contains(&p) {
            self.overlay_paths.push(p);
        }
    }

    /// Remove all registered static `TXGO` overlay paths.
    pub fn clear_overlay_paths(&mut self) {
        self.overlay_paths.clear();
    }

    pub fn overlay_paths(&self) -> &[String] {
        &self.overlay_paths
    }

    /// Mount an ephemeral in-memory overlay of private sites (replaces any existing mount of the same `name`).
    pub fn mount_overlay(&mut self, name: impl Into<String>, sites: Vec<OverlaySiteInput>) -> usize {
        let name = name.into();
        self.mounted_overlays.retain(|o| o.name != name);
        let ov = MountedOverlay::from_inputs(name, sites);
        let count = ov.sites.len();
        if count > 0 {
            self.mounted_overlays.push(ov);
        }
        count
    }

    /// Mount a GeoJSON `FeatureCollection` / `.geojsonl` string directly into RAM (0 network RTTs).
    pub fn mount_geojson(&mut self, name: impl Into<String>, geojson_str: &str) -> Result<usize> {
        let sites = parse_overlay_geojson(geojson_str)?;
        Ok(self.mount_overlay(name, sites))
    }

    /// Unmount an in-memory overlay by name (or remove a static `TXGO` overlay path matching `name`).
    pub fn unmount_overlay(&mut self, name: &str) -> bool {
        let before_mem = self.mounted_overlays.len();
        self.mounted_overlays.retain(|o| o.name != name);
        let before_paths = self.overlay_paths.len();
        self.overlay_paths.retain(|p| p != name);
        self.mounted_overlays.len() < before_mem || self.overlay_paths.len() < before_paths
    }

    pub(crate) fn mounted_overlays(&self) -> &[MountedOverlay] {
        &self.mounted_overlays
    }

    pub fn has_overlays(&self) -> bool {
        !self.mounted_overlays.is_empty() || !self.overlay_paths.is_empty()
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

    pub(super) fn fetch_raw<'a>(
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
        for probe_len in [
            INITIAL_PROBE_BYTES,
            TZ_INITIAL_PROBE_BYTES,
            LAYER_INITIAL_PROBE_BYTES,
        ] {
            let probe_key = BlockKey {
                path: path.to_string(),
                offset: 0,
                len: probe_len,
            };
            if let Some(buf) = self.raw_ranges.get(&probe_key) {
                let end = offset.saturating_add(len as u64) as usize;
                if end <= buf.len() {
                    self.cur_stats.cache_hits += 1;
                    self.total_cache_hits += 1;
                    return Some(&buf[offset as usize..end]);
                }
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

    pub(super) fn ensure_router(&mut self, path: &str, missing: &mut Vec<RangeReq>) -> Result<Option<RouterRoot>> {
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

    pub(super) fn ensure_shard(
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

    pub(super) fn get_router_attr_block(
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

    pub(super) fn get_router_admin_block(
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

    pub(super) fn get_shard_attr_block(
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

    pub(super) fn get_shard_post_block(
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

    pub(super) fn get_shard_ent_block(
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

    pub(super) fn get_shard_addr_block(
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

    pub(super) fn get_shard_admin_block(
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

    pub(crate) fn ensure_tz_root(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<TzRoot>> {
        if let Some(root) = self.tz_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(root.clone()));
        }
        let Some(probe) = self.fetch_raw(path, 0, TZ_INITIAL_PROBE_BYTES, true, missing) else {
            return Ok(None);
        };
        let (comp, root_blk) = decode_tz_header(probe)?;
        let root_end = (root_blk.offset as usize) + (root_blk.comp_len as usize);
        let root = if root_end <= probe.len() {
            decode_tz_root(comp, &probe[root_blk.offset as usize..root_end], root_blk.raw_len)?
        } else {
            let Some(bytes) = self.fetch_raw(path, root_blk.offset, root_blk.comp_len, false, missing)
            else {
                return Ok(None);
            };
            decode_tz_root(comp, bytes, root_blk.raw_len)?
        };
        let _ = TZ_HEADER_SIZE;
        self.tz_roots.insert(path.to_string(), root.clone());
        Ok(Some(root))
    }

    pub(crate) fn get_tz_poly(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<geo::Polygon<f64>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(p) = self.tz_polys.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(p.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let poly = decode_tz_polygon(&raw)?;
        self.tz_polys.insert(key, poly.clone());
        Ok(Some(poly))
    }

    pub(crate) fn get_tz_tzif(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<u8>>> {
        if bref.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.tz_tzifs.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        self.tz_tzifs.insert(key, raw.clone());
        Ok(Some(raw))
    }

    pub(crate) fn ensure_layer(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<LayerRoot>> {
        if let Some(root) = self.layer_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(root.clone()));
        }
        let Some(probe) = self.fetch_raw(path, 0, LAYER_INITIAL_PROBE_BYTES, true, missing) else {
            return Ok(None);
        };
        let probe_owned = probe.to_vec();
        let (comp, _n_feats, root_comp_len, root_raw_len) = decode_layer_header(&probe_owned)?;
        let root_off = crate::layer::LAYER_HEADER_SIZE as u64;
        let root_end = (root_off as usize) + (root_comp_len as usize);
        let root = if root_end <= probe_owned.len() {
            decode_layer_root(&probe_owned[root_off as usize..root_end], comp, root_raw_len as usize)?
        } else {
            let Some(bytes) = self.fetch_raw(path, root_off, root_comp_len, false, missing) else {
                return Ok(None);
            };
            decode_layer_root(bytes, comp, root_raw_len as usize)?
        };
        self.layer_roots.insert(path.to_string(), root.clone());
        Ok(Some(root))
    }

    pub(crate) fn get_layer_feature(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<DecodedLayerFeature>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(f) = self.layer_features.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(f.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let feat = decode_feature_block(bytes, comp, bref.raw_len as usize)?;
        self.layer_features.insert(key, feat.clone());
        Ok(Some(feat))
    }

    pub(crate) fn ensure_overlay(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<OverlayRoot>> {
        if let Some(root) = self.overlay_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(root.clone()));
        }
        let Some(probe) = self.fetch_raw(path, 0, OVERLAY_INITIAL_PROBE_BYTES, true, missing) else {
            return Ok(None);
        };
        let probe_owned = probe.to_vec();
        let (comp, _site_count, root_comp_len, root_raw_len) = decode_overlay_header(&probe_owned)?;
        let root_off = OVERLAY_HEADER_SIZE as u64;
        let root_end = (root_off as usize) + (root_comp_len as usize);
        let root = if root_end <= probe_owned.len() {
            decode_overlay_root(&probe_owned[root_off as usize..root_end], comp, root_raw_len as usize)?
        } else {
            let Some(bytes) = self.fetch_raw(path, root_off, root_comp_len, false, missing) else {
                return Ok(None);
            };
            decode_overlay_root(bytes, comp, root_raw_len as usize)?
        };
        self.overlay_roots.insert(path.to_string(), root.clone());
        Ok(Some(root))
    }

    pub(crate) fn get_overlay_site_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<OverlaySite>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.overlay_site_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let rows = decode_overlay_site_block(bytes, comp, bref.raw_len as usize)?;
        self.overlay_site_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }

    pub(crate) fn get_overlay_term_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Vec<OverlayTermRow>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.overlay_term_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(v.clone()));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let rows = decode_overlay_term_block(bytes, comp, bref.raw_len as usize)?;
        self.overlay_term_blocks.insert(key, rows.clone());
        Ok(Some(rows))
    }
}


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
