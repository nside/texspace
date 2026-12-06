//! Session-scoped immutable byte-range & zero-clone `Arc<T>` decoded-block cache + synchronous driver.
//!
//! On native targets, [`TxgCache::with_shared`] optionally attaches a 16-shard lock-striped
//! [`crate::mmap::SharedBlockCache`] so all worker threads share decoded `Arc<T>` roots and blocks.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};

use crate::codec::*;
use crate::format::*;
use crate::layer::{
    DecodedLayerFeature, LAYER_INITIAL_PROBE_BYTES, LayerRoot, decode_feature_block,
    decode_layer_header, decode_layer_root,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::mmap::{SharedBlockCache, SharedBlockKey, SharedDecodedBlock};
use crate::overlay::{
    MountedOverlay, OVERLAY_HEADER_SIZE, OVERLAY_INITIAL_PROBE_BYTES, OverlayRoot, OverlaySite,
    OverlaySiteInput, OverlayTermRow, decode_overlay_header, decode_overlay_root,
    decode_overlay_site_block, decode_overlay_term_block, parse_overlay_geojson,
};
use crate::tz::{
    TZ_HEADER_SIZE, TZ_INITIAL_PROBE_BYTES, TzRoot, decode_tz_header, decode_tz_polygon,
    decode_tz_root,
};
use crate::v3::{
    AdminNameEntry, PoiFence, RgeoTile, decode_addr_block_v3, decode_admin_names_block,
    decode_attr_block_v3, decode_attr_shard_block_v3, decode_ent_block_v3, decode_poi_block_v3,
    decode_post_page_v3, decode_rgeo_tile, decode_router_admin_block_v3,
};
use super::types::*;

// ---------------------------------------------------------------------------
// Persistent Zero-Clone `Arc<T>` Block Cache (Bounded Memory + Shared Pool)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
const DEFAULT_MAX_DECODED_BLOCKS: usize = 512;
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_MAX_DECODED_BLOCKS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlockKey {
    path: String,
    offset: u64,
    len: u32,
}

#[cfg(not(target_arch = "wasm32"))]
impl BlockKey {
    fn to_shared(&self) -> SharedBlockKey {
        SharedBlockKey {
            path: self.path.clone(),
            offset: self.offset,
            len: self.len,
        }
    }
}

type PostPairs = Vec<(u64, u32)>;
type PostPageLists = Vec<PostPairs>;

/// O(1) normalized-name lookup index built lazily once per decoded macro admin table
/// so bare place queries never O(N)-scan 100k+ macro rows with per-row NFKC normalization.
pub(super) struct MacroAdminIndex {
    pub(super) exact: HashMap<String, Vec<usize>>,
    pub(super) high_pop: Vec<(usize, String)>,
}

fn admin_names_to_macros(entries: Vec<AdminNameEntry>) -> Vec<TxgAdmin> {
    entries
        .into_iter()
        .map(|an| TxgAdmin {
            s2_cell: 0,
            layer: an.layer,
            pop_q8: an.pop_q8,
            lat: 0.0,
            lon: 0.0,
            name: an.name,
            geometry: None,
        })
        .collect()
}

/// Session-scoped immutable range & zero-clone `Arc<T>` decoded-block cache with bounded eviction.
pub struct TxgCache {
    #[cfg(not(target_arch = "wasm32"))]
    shared: Option<Arc<SharedBlockCache>>,
    raw_ranges: HashMap<BlockKey, Vec<u8>>,
    routers: HashMap<String, (RouterHeader, Arc<RouterRoot>)>,
    shards: HashMap<String, (ShardHeader, Arc<ShardRoot>)>,
    router_attr_blocks: HashMap<BlockKey, (u64, Arc<Vec<AttrShardRow>>)>,
    router_admin_blocks: HashMap<BlockKey, (u64, Arc<Vec<RouterAdminRow>>)>,
    shard_attr_blocks: HashMap<BlockKey, (u64, Arc<Vec<AttrRow>>)>,
    shard_post_blocks: HashMap<BlockKey, (u64, Arc<PostPairs>)>,
    shard_post_pages: HashMap<BlockKey, (u64, Arc<PostPageLists>)>,
    shard_ent_blocks: HashMap<BlockKey, (u64, Arc<Vec<TxgEntity>>)>,
    shard_addr_blocks: HashMap<BlockKey, (u64, Arc<Vec<TxgAddr>>)>,
    shard_admin_blocks: HashMap<BlockKey, Arc<Vec<TxgAdmin>>>,
    shard_admin_names: HashMap<BlockKey, Arc<Vec<TxgAdmin>>>,
    shard_macro_indices: HashMap<usize, Arc<MacroAdminIndex>>,
    shard_rgeo_tiles: HashMap<BlockKey, (u64, Arc<RgeoTile>)>,
    tz_roots: HashMap<String, Arc<TzRoot>>,
    tz_polys: HashMap<BlockKey, (u64, Arc<geo::Polygon<f64>>)>,
    tz_tzifs: HashMap<BlockKey, Arc<Vec<u8>>>,
    layer_roots: HashMap<String, Arc<LayerRoot>>,
    layer_features: HashMap<BlockKey, (u64, Arc<DecodedLayerFeature>)>,
    overlay_paths: Vec<String>,
    mounted_overlays: Vec<MountedOverlay>,
    overlay_roots: HashMap<String, Arc<OverlayRoot>>,
    overlay_site_blocks: HashMap<BlockKey, (u64, Arc<Vec<OverlaySite>>)>,
    overlay_term_blocks: HashMap<BlockKey, (u64, Arc<Vec<OverlayTermRow>>)>,
    tick: u64,
    max_decoded_blocks: usize,
    cur_stats: RangeStats,
    pub total_bytes_fetched: u64,
    pub total_range_requests: u64,
    pub total_cache_hits: u64,
}

impl Default for TxgCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_MAX_DECODED_BLOCKS)
    }
}

impl TxgCache {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_shared(shared: Arc<SharedBlockCache>) -> Self {
        let mut c = Self::with_capacity(512);
        c.shared = Some(shared);
        c
    }

    pub fn with_capacity(max_decoded_blocks: usize) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            shared: None,
            raw_ranges: HashMap::new(),
            routers: HashMap::new(),
            shards: HashMap::new(),
            router_attr_blocks: HashMap::new(),
            router_admin_blocks: HashMap::new(),
            shard_attr_blocks: HashMap::new(),
            shard_post_blocks: HashMap::new(),
            shard_post_pages: HashMap::new(),
            shard_ent_blocks: HashMap::new(),
            shard_addr_blocks: HashMap::new(),
            shard_admin_blocks: HashMap::new(),
            shard_admin_names: HashMap::new(),
            shard_macro_indices: HashMap::new(),
            shard_rgeo_tiles: HashMap::new(),
            tz_roots: HashMap::new(),
            tz_polys: HashMap::new(),
            tz_tzifs: HashMap::new(),
            layer_roots: HashMap::new(),
            layer_features: HashMap::new(),
            overlay_paths: Vec::new(),
            mounted_overlays: Vec::new(),
            overlay_roots: HashMap::new(),
            overlay_site_blocks: HashMap::new(),
            overlay_term_blocks: HashMap::new(),
            tick: 0,
            max_decoded_blocks: max_decoded_blocks.max(64),
            cur_stats: RangeStats::default(),
            total_bytes_fetched: 0,
            total_range_requests: 0,
            total_cache_hits: 0,
        }
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    #[inline]
    fn leaf_block_count(&self) -> usize {
        self.router_attr_blocks.len()
            + self.router_admin_blocks.len()
            + self.shard_attr_blocks.len()
            + self.shard_post_blocks.len()
            + self.shard_post_pages.len()
            + self.shard_ent_blocks.len()
            + self.shard_addr_blocks.len()
            + self.shard_rgeo_tiles.len()
            + self.tz_polys.len()
            + self.layer_features.len()
            + self.overlay_site_blocks.len()
            + self.overlay_term_blocks.len()
    }

    fn maybe_evict(&mut self) {
        let total = self.leaf_block_count();
        if total <= self.max_decoded_blocks {
            return;
        }
        let mut ticks: Vec<u64> = Vec::with_capacity(total);
        ticks.extend(self.router_attr_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.router_admin_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.shard_attr_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.shard_post_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.shard_post_pages.values().map(|(t, _)| *t));
        ticks.extend(self.shard_ent_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.shard_addr_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.shard_rgeo_tiles.values().map(|(t, _)| *t));
        ticks.extend(self.tz_polys.values().map(|(t, _)| *t));
        ticks.extend(self.layer_features.values().map(|(t, _)| *t));
        ticks.extend(self.overlay_site_blocks.values().map(|(t, _)| *t));
        ticks.extend(self.overlay_term_blocks.values().map(|(t, _)| *t));
        let mid = ticks.len() / 2;
        if mid == 0 {
            return;
        }
        ticks.select_nth_unstable(mid);
        let cutoff = ticks[mid];
        self.router_attr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.router_admin_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_attr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_post_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_post_pages.retain(|_, (t, _)| *t > cutoff);
        self.shard_ent_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_addr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_rgeo_tiles.retain(|_, (t, _)| *t > cutoff);
        self.tz_polys.retain(|_, (t, _)| *t > cutoff);
        self.layer_features.retain(|_, (t, _)| *t > cutoff);
        self.overlay_site_blocks.retain(|_, (t, _)| *t > cutoff);
        self.overlay_term_blocks.retain(|_, (t, _)| *t > cutoff);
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
            + self.routers.len()
            + self.shards.len()
            + self.shard_admin_blocks.len()
            + self.shard_admin_names.len()
            + self.leaf_block_count()
    }

    pub fn add_overlay_path(&mut self, path: impl Into<String>) {
        let p = path.into();
        if !p.is_empty() && !self.overlay_paths.contains(&p) {
            self.overlay_paths.push(p);
        }
    }

    pub fn clear_overlay_paths(&mut self) {
        self.overlay_paths.clear();
    }

    pub fn overlay_paths(&self) -> &[String] {
        &self.overlay_paths
    }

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

    pub fn mount_geojson(&mut self, name: impl Into<String>, geojson_str: &str) -> Result<usize> {
        let sites = parse_overlay_geojson(geojson_str)?;
        Ok(self.mount_overlay(name, sites))
    }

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

    pub fn finish_round(&mut self) {
        self.cur_stats.rtt_rounds += 1;
    }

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
        // Check any cached `offset == 0` contiguous boot window (e.g. TXS3 `ShardRoot + ADMIN_NAMES`).
        let mut boot_hit: Option<BlockKey> = None;
        let end = offset.saturating_add(len as u64) as usize;
        for (k, buf) in &self.raw_ranges {
            if k.offset == 0 && k.path == path && end <= buf.len() {
                boot_hit = Some(k.clone());
                break;
            }
        }
        if let Some(bk) = boot_hit {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return self.raw_ranges.get(&bk).map(|buf| &buf[offset as usize..end]);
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

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn ensure_router_pub(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<RouterRoot>>> {
        self.ensure_router(path, missing)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn ensure_shard_pub(
        &mut self,
        path: &str,
        root_hint_bytes: Option<u32>,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<ShardRoot>>> {
        self.ensure_shard(path, root_hint_bytes, missing)
    }

    pub(super) fn ensure_router(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<RouterRoot>>> {
        if let Some((_, root)) = self.routers.get(path) {
            return Ok(Some(Arc::clone(root)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some((hdr, root)) = sh.get_router(path) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                self.routers.insert(path.to_string(), (hdr, Arc::clone(&root)));
                return Ok(Some(root));
            }
        }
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
        let root = Arc::new(RouterRoot::decode_versioned(
            &raw,
            hdr.version,
            hdr.compression,
            hdr.root_offset + hdr.root_comp_len,
        )?);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_router(path.to_string(), hdr.clone(), Arc::clone(&root));
        }
        self.routers.insert(path.to_string(), (hdr, Arc::clone(&root)));
        Ok(Some(root))
    }

    pub(super) fn ensure_shard(
        &mut self,
        path: &str,
        root_hint_bytes: Option<u32>,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<ShardRoot>>> {
        if let Some((_, root)) = self.shards.get(path) {
            return Ok(Some(Arc::clone(root)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some((hdr, root)) = sh.get_shard(path) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                self.shards.insert(path.to_string(), (hdr, Arc::clone(&root)));
                return Ok(Some(root));
            }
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
        let root = Arc::new(ShardRoot::decode_versioned(
            &raw,
            hdr.version,
            hdr.compression,
            hdr.root_offset + hdr.root_comp_len,
        )?);
        // TXS3 Boot Piggyback: if `admin_names_block` sits inside the same `0..probe_len`
        // buffer we just fetched, decode and cache it RIGHT NOW for 0 extra RTTs!
        if root.version >= 3 && !root.admin_names_block.is_empty() {
            let an = root.admin_names_block;
            let an_end = (an.offset + an.comp_len as u64) as usize;
            if an_end <= head_owned.len() {
                if let Ok(an_raw) =
                    decompress_block(&head_owned[an.offset as usize..an_end], hdr.compression, an.raw_len as usize)
                {
                    if let Ok(entries) = decode_admin_names_block(&an_raw) {
                        let key = BlockKey {
                            path: path.to_string(),
                            offset: an.offset,
                            len: an.comp_len,
                        };
                        let arc = Arc::new(admin_names_to_macros(entries));
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some(ref sh) = self.shared {
                            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardAdminNames(Arc::clone(&arc)));
                        }
                        self.shard_admin_names.insert(key, arc);
                    }
                }
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_shard(path.to_string(), hdr.clone(), Arc::clone(&root));
        }
        self.shards.insert(path.to_string(), (hdr, Arc::clone(&root)));
        Ok(Some(root))
    }

    pub(super) fn get_router_attr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<AttrShardRow>>>> {
        let ver = self.routers.get(path).map(|(h, _)| h.version).unwrap_or(2);
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.router_attr_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.router_attr_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::RouterAttr(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.router_attr_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(if ver >= 3 {
            decode_attr_shard_block_v3(&raw)?
        } else {
            decode_attr_shard_block(&raw)?
        });
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::RouterAttr(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.router_attr_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(super) fn get_router_admin_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<RouterAdminRow>>>> {
        let ver = self.routers.get(path).map(|(h, _)| h.version).unwrap_or(2);
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.router_admin_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.router_admin_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::RouterAdmin(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.router_admin_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(if ver >= 3 {
            decode_router_admin_block_v3(&raw)?
        } else {
            decode_router_admin_block(&raw)?
        });
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::RouterAdmin(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.router_admin_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(super) fn get_shard_attr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<AttrRow>>>> {
        let (ver, data_base) = self
            .shards
            .get(path)
            .map(|(h, _)| (h.version, h.root_offset + h.root_comp_len))
            .unwrap_or((2, 0));
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.shard_attr_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_attr_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardAttr(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_attr_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(if ver >= 3 {
            decode_attr_block_v3(&raw, data_base)?
        } else {
            decode_attr_block(&raw)?
        });
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardAttr(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.shard_attr_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(super) fn get_shard_post_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<PostPairs>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.shard_post_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_post_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardPost(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_post_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(decode_post_block(&raw)?);
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardPost(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.shard_post_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    /// TXS3 bucketed `POST` page fetcher (packs ~40–60 spilled attrs per page; zero `POST_dir` in `ShardRoot`).
    pub(super) fn get_shard_post_page(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<PostPageLists>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.shard_post_pages.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_post_pages.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardPostPage(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_post_pages.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let pages = Arc::new(decode_post_page_v3(&raw)?);
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardPostPage(Arc::clone(&pages)));
        }
        let t = self.next_tick();
        self.shard_post_pages.insert(key, (t, Arc::clone(&pages)));
        self.maybe_evict();
        Ok(Some(pages))
    }

    pub(super) fn get_shard_ent_block(
        &mut self,
        path: &str,
        comp: Compression,
        ef: EntFence,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgEntity>>>> {
        let ver = self.shards.get(path).map(|(h, _)| h.version).unwrap_or(2);
        let key = BlockKey {
            path: path.to_string(),
            offset: ef.block.offset,
            len: ef.block.comp_len,
        };
        if self.shard_ent_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_ent_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardEnt(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_ent_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, ef.block.offset, ef.block.comp_len, false, missing)
        else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, ef.block.raw_len as usize)?;
        let rows = Arc::new(if ver >= 3 {
            decode_ent_block_v3(&raw, ef.first_hilbert_id)?
        } else {
            decode_ent_block(&raw, ef.first_hilbert_id)?
        });
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardEnt(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.shard_ent_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    /// TXS3 compact Hilbert `POIS` block fetcher (shares `shard_ent_blocks` cache by disjoint byte offset).
    pub(super) fn get_shard_poi_block(
        &mut self,
        path: &str,
        comp: Compression,
        pf: PoiFence,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgEntity>>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: pf.block.offset,
            len: pf.block.comp_len,
        };
        if self.shard_ent_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_ent_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardEnt(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_ent_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, pf.block.offset, pf.block.comp_len, false, missing)
        else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, pf.block.raw_len as usize)?;
        let rows = Arc::new(decode_poi_block_v3(&raw)?);
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardEnt(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.shard_ent_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(super) fn get_shard_addr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgAddr>>>> {
        let ver = self.shards.get(path).map(|(h, _)| h.version).unwrap_or(2);
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.shard_addr_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_addr_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardAddr(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_addr_blocks.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(if ver >= 3 {
            decode_addr_block_v3(&raw)?
        } else {
            decode_addr_block(&raw)?
        });
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardAddr(Arc::clone(&rows)));
        }
        let t = self.next_tick();
        self.shard_addr_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(super) fn get_shard_admin_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgAdmin>>>> {
        if bref.is_empty() {
            return Ok(Some(Arc::new(Vec::new())));
        }
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_admin_blocks.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(v)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardAdmin(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                self.shard_admin_blocks.insert(key, Arc::clone(&v));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(decode_admin_block(&raw)?);
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardAdmin(Arc::clone(&rows)));
        }
        self.shard_admin_blocks.insert(key, Arc::clone(&rows));
        Ok(Some(rows))
    }

    /// TXS3 compact `ADMIN_NAMES` block cached directly as `Arc<Vec<TxgAdmin>>` (zero per-query
    /// string cloning across search, reverse, autocomplete, and nearby!).
    pub(super) fn get_shard_admin_names(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgAdmin>>>> {
        if bref.is_empty() {
            return Ok(Some(Arc::new(Vec::new())));
        }
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.shard_admin_names.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(v)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardAdminNames(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                self.shard_admin_names.insert(key, Arc::clone(&v));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let rows = Arc::new(admin_names_to_macros(decode_admin_names_block(&raw)?));
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(
                key.to_shared(),
                SharedDecodedBlock::ShardAdminNames(Arc::clone(&rows)),
            );
        }
        self.shard_admin_names.insert(key, Arc::clone(&rows));
        Ok(Some(rows))
    }

    /// Lazily build and cache an O(1) normalized-name index for a decoded `Arc<Vec<TxgAdmin>>`.
    pub(super) fn get_or_build_macro_index(
        &mut self,
        macros: &Arc<Vec<TxgAdmin>>,
    ) -> Arc<MacroAdminIndex> {
        let ptr_key = Arc::as_ptr(macros) as usize;
        if let Some(idx) = self.shard_macro_indices.get(&ptr_key) {
            return Arc::clone(idx);
        }
        let mut exact: HashMap<String, Vec<usize>> = HashMap::with_capacity(macros.len());
        let mut high_pop: Vec<(usize, String)> = Vec::new();
        for (i, a) in macros.iter().enumerate() {
            let norm = texspace_text::normalize_attribute(&a.name);
            if norm.is_empty() {
                continue;
            }
            if a.popularity() >= 0.72 {
                high_pop.push((i, norm.clone()));
            }
            exact.entry(norm).or_default().push(i);
        }
        let idx = Arc::new(MacroAdminIndex { exact, high_pop });
        self.shard_macro_indices.insert(ptr_key, Arc::clone(&idx));
        idx
    }

    /// TXS3 Hilbert `RGEO` spatial reverse tile fetcher.
    pub(super) fn get_shard_rgeo_tile(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<RgeoTile>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.shard_rgeo_tiles.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.shard_rgeo_tiles.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(SharedDecodedBlock::ShardRgeo(v)) = sh.get_block(&key.to_shared()) {
                self.cur_stats.cache_hits += 1;
                self.total_cache_hits += 1;
                let t = self.next_tick();
                self.shard_rgeo_tiles.insert(key, (t, Arc::clone(&v)));
                return Ok(Some(v));
            }
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let tile = Arc::new(decode_rgeo_tile(&raw)?);
        self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::ShardRgeo(Arc::clone(&tile)));
        }
        let t = self.next_tick();
        self.shard_rgeo_tiles.insert(key, (t, Arc::clone(&tile)));
        self.maybe_evict();
        Ok(Some(tile))
    }

    pub(crate) fn ensure_tz_root(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<TzRoot>>> {
        if let Some(root) = self.tz_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(root)));
        }
        let Some(probe) = self.fetch_raw(path, 0, TZ_INITIAL_PROBE_BYTES, true, missing) else {
            return Ok(None);
        };
        let probe_owned = probe.to_vec();
        let (comp, root_blk) = decode_tz_header(&probe_owned)?;
        let root_end = (root_blk.offset as usize) + (root_blk.comp_len as usize);
        let root = if root_end <= probe_owned.len() {
            decode_tz_root(comp, &probe_owned[root_blk.offset as usize..root_end], root_blk.raw_len)?
        } else {
            let Some(bytes) = self.fetch_raw(path, root_blk.offset, root_blk.comp_len, false, missing)
            else {
                return Ok(None);
            };
            decode_tz_root(comp, bytes, root_blk.raw_len)?
        };
        let _ = TZ_HEADER_SIZE;
        let root = Arc::new(root);
        self.tz_roots.insert(path.to_string(), Arc::clone(&root));
        Ok(Some(root))
    }

    pub(crate) fn get_tz_poly(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<geo::Polygon<f64>>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.tz_polys.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.tz_polys.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = decompress_block(bytes, comp, bref.raw_len as usize)?;
        let poly = Arc::new(decode_tz_polygon(&raw)?);
        self.raw_ranges.remove(&key);
        let t = self.next_tick();
        self.tz_polys.insert(key, (t, Arc::clone(&poly)));
        self.maybe_evict();
        Ok(Some(poly))
    }

    pub(crate) fn get_tz_tzif(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<u8>>>> {
        if bref.is_empty() {
            return Ok(Some(Arc::new(Vec::new())));
        }
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if let Some(v) = self.tz_tzifs.get(&key) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(v)));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let raw = Arc::new(decompress_block(bytes, comp, bref.raw_len as usize)?);
        self.raw_ranges.remove(&key);
        self.tz_tzifs.insert(key, Arc::clone(&raw));
        Ok(Some(raw))
    }

    pub(crate) fn ensure_layer(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<LayerRoot>>> {
        if let Some(root) = self.layer_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(root)));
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
        let root = Arc::new(root);
        self.layer_roots.insert(path.to_string(), Arc::clone(&root));
        Ok(Some(root))
    }

    pub(crate) fn get_layer_feature(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<DecodedLayerFeature>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.layer_features.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.layer_features.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let feat = Arc::new(decode_feature_block(bytes, comp, bref.raw_len as usize)?);
        self.raw_ranges.remove(&key);
        let t = self.next_tick();
        self.layer_features.insert(key, (t, Arc::clone(&feat)));
        self.maybe_evict();
        Ok(Some(feat))
    }

    pub(crate) fn ensure_overlay(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<OverlayRoot>>> {
        if let Some(root) = self.overlay_roots.get(path) {
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            return Ok(Some(Arc::clone(root)));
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
        let root = Arc::new(root);
        self.overlay_roots.insert(path.to_string(), Arc::clone(&root));
        Ok(Some(root))
    }

    pub(crate) fn get_overlay_site_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<OverlaySite>>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.overlay_site_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.overlay_site_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let rows = Arc::new(decode_overlay_site_block(bytes, comp, bref.raw_len as usize)?);
        self.raw_ranges.remove(&key);
        let t = self.next_tick();
        self.overlay_site_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
        Ok(Some(rows))
    }

    pub(crate) fn get_overlay_term_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<OverlayTermRow>>>> {
        let key = BlockKey {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        };
        if self.overlay_term_blocks.contains_key(&key) {
            let t = self.next_tick();
            self.cur_stats.cache_hits += 1;
            self.total_cache_hits += 1;
            let entry = self.overlay_term_blocks.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        let Some(bytes) = self.fetch_raw(path, bref.offset, bref.comp_len, false, missing) else {
            return Ok(None);
        };
        let rows = Arc::new(decode_overlay_term_block(bytes, comp, bref.raw_len as usize)?);
        self.raw_ranges.remove(&key);
        let t = self.next_tick();
        self.overlay_term_blocks.insert(key, (t, Arc::clone(&rows)));
        self.maybe_evict();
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
