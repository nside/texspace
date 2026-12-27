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
use crate::v4::{
    AdminNameEntry, PoiFence, PoiTokRow, RgeoTile, TrigramRow, decode_addr_block,
    decode_admin_names_block, decode_attr_block, decode_attr_shard_block, decode_ent_block,
    decode_poi_block, decode_poi_tok_block, decode_post_page, decode_rgeo_tile,
    decode_router_admin_block, decode_trigram_block,
};
use super::types::*;

// ---------------------------------------------------------------------------
// Persistent Zero-Clone `Arc<T>` Block Cache (Bounded Memory + Shared Pool)
// ---------------------------------------------------------------------------

#[cfg(target_arch = "wasm32")]
const DEFAULT_MAX_DECODED_BLOCKS: usize = 1024;
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_MAX_DECODED_BLOCKS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlockKey {
    path: String,
    offset: u64,
    len: u32,
}

impl BlockKey {
    #[inline]
    fn new(path: &str, bref: BlockRef) -> Self {
        Self {
            path: path.to_string(),
            offset: bref.offset,
            len: bref.comp_len,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn to_shared(&self) -> SharedBlockKey {
        SharedBlockKey {
            path: self.path.clone(),
            offset: self.offset,
            len: self.len,
        }
    }
}

macro_rules! fetch_lru_shared {
    ($self:expr, $map:ident, $variant:ident, $path:expr, $bref:expr, $missing:expr, |$bytes:ident| $decode:expr) => {{
        let key = BlockKey::new($path, $bref);
        if $self.$map.contains_key(&key) {
            let t = $self.next_tick();
            $self.record_cache_hit();
            let entry = $self.$map.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = $self.shared {
            if let Some(SharedDecodedBlock::$variant(v)) = sh.get_block(&key.to_shared()) {
                $self.record_cache_hit();
                let t = $self.next_tick();
                $self.$map.insert(key, (t, Arc::clone(&v)));
                $self.maybe_evict();
                return Ok(Some(v));
            }
        }
        let Some($bytes) = $self.fetch_raw($path, $bref.offset, $bref.comp_len, false, $missing)
        else {
            return Ok(None);
        };
        let val = Arc::new($decode?);
        $self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = $self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::$variant(Arc::clone(&val)));
        }
        let t = $self.next_tick();
        $self.$map.insert(key, (t, Arc::clone(&val)));
        $self.maybe_evict();
        Ok(Some(val))
    }};
}

macro_rules! fetch_pinned_shared {
    ($self:expr, $map:ident, $variant:ident, $path:expr, $bref:expr, $missing:expr, |$bytes:ident| $decode:expr) => {{
        let key = BlockKey::new($path, $bref);
        if let Some(v) = $self.$map.get(&key).map(Arc::clone) {
            $self.record_cache_hit();
            return Ok(Some(v));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = $self.shared {
            if let Some(SharedDecodedBlock::$variant(v)) = sh.get_block(&key.to_shared()) {
                $self.record_cache_hit();
                $self.$map.insert(key, Arc::clone(&v));
                return Ok(Some(v));
            }
        }
        let Some($bytes) = $self.fetch_raw($path, $bref.offset, $bref.comp_len, false, $missing)
        else {
            return Ok(None);
        };
        let val = Arc::new($decode?);
        $self.raw_ranges.remove(&key);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = $self.shared {
            sh.put_block(key.to_shared(), SharedDecodedBlock::$variant(Arc::clone(&val)));
        }
        $self.$map.insert(key, Arc::clone(&val));
        Ok(Some(val))
    }};
}

macro_rules! fetch_lru_local {
    ($self:expr, $map:ident, $path:expr, $bref:expr, $missing:expr, |$bytes:ident| $decode:expr) => {{
        let key = BlockKey::new($path, $bref);
        if $self.$map.contains_key(&key) {
            let t = $self.next_tick();
            $self.record_cache_hit();
            let entry = $self.$map.get_mut(&key).unwrap();
            entry.0 = t;
            return Ok(Some(Arc::clone(&entry.1)));
        }
        let Some($bytes) = $self.fetch_raw($path, $bref.offset, $bref.comp_len, false, $missing)
        else {
            return Ok(None);
        };
        let val = Arc::new($decode?);
        $self.raw_ranges.remove(&key);
        let t = $self.next_tick();
        $self.$map.insert(key, (t, Arc::clone(&val)));
        $self.maybe_evict();
        Ok(Some(val))
    }};
}

macro_rules! fetch_probed_root {
    ($self:expr, $map:ident, $path:expr, $probe_bytes:expr, $missing:expr,
     |$probe:ident| $parse_hdr:expr, |$bytes:ident, $hdr:ident| $decode:expr) => {{
        if let Some(root) = $self.$map.get($path).map(Arc::clone) {
            $self.record_cache_hit();
            return Ok(Some(root));
        }
        let Some(probe_ref) = $self.fetch_raw($path, 0, $probe_bytes, true, $missing) else {
            return Ok(None);
        };
        let $probe = probe_ref.to_vec();
        let (root_off, root_comp_len, $hdr) = $parse_hdr?;
        let root_end = (root_off as usize) + (root_comp_len as usize);
        let root = if root_end <= $probe.len() {
            let $bytes = &$probe[root_off as usize..root_end];
            $decode?
        } else {
            let Some($bytes) = $self.fetch_raw($path, root_off, root_comp_len, false, $missing)
            else {
                return Ok(None);
            };
            $decode?
        };
        let root = Arc::new(root);
        $self.$map.insert($path.to_string(), Arc::clone(&root));
        Ok(Some(root))
    }};
}

type PostPairs = Vec<(u64, u32)>;
type PostPageLists = Vec<PostPairs>;

/// O(1) normalized-name lookup index built lazily once per decoded macro admin table
/// so bare place queries never O(N)-scan 100k+ macro rows with per-row NFKC normalization.
pub(crate) struct MacroAdminIndex {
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
    available_shards: Option<Arc<std::collections::HashSet<String>>>,
    raw_ranges: HashMap<BlockKey, Vec<u8>>,
    routers: HashMap<String, (RouterHeader, Arc<RouterRoot>)>,
    shards: HashMap<String, (ShardHeader, Arc<ShardRoot>)>,
    router_attr_blocks: HashMap<BlockKey, (u64, Arc<Vec<AttrShardRow>>)>,
    router_admin_blocks: HashMap<BlockKey, (u64, Arc<Vec<RouterAdminRow>>)>,
    router_trigram_blocks: HashMap<BlockKey, (u64, Arc<Vec<TrigramRow>>)>,
    shard_attr_blocks: HashMap<BlockKey, (u64, Arc<Vec<AttrRow>>)>,
    shard_post_pages: HashMap<BlockKey, (u64, Arc<PostPageLists>)>,
    shard_ent_blocks: HashMap<BlockKey, (u64, Arc<Vec<TxgEntity>>)>,
    shard_addr_blocks: HashMap<BlockKey, (u64, Arc<Vec<TxgAddr>>)>,
    shard_admin_blocks: HashMap<BlockKey, Arc<Vec<TxgAdmin>>>,
    shard_admin_names: HashMap<BlockKey, Arc<Vec<TxgAdmin>>>,
    shard_macro_indices: HashMap<usize, (Arc<Vec<TxgAdmin>>, Arc<MacroAdminIndex>)>,
    shard_rgeo_tiles: HashMap<BlockKey, (u64, Arc<RgeoTile>)>,
    shard_poi_tok_blocks: HashMap<BlockKey, (u64, Arc<Vec<PoiTokRow>>)>,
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
    query_start_tick: u64,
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

    /// Restrict routed shard probes to a known set of locally installed relative paths
    /// (e.g. `{"shards/us_ca.txg", "shards/us_ny.txg"}`) so regional pulls never fail on missing shards.
    pub fn set_available_shards(&mut self, shards: Arc<std::collections::HashSet<String>>) {
        self.available_shards = Some(shards);
    }

    #[inline]
    pub(crate) fn is_shard_available(&self, rel_path: &str) -> bool {
        match &self.available_shards {
            Some(set) => set.contains(rel_path),
            None => true,
        }
    }

    pub fn with_capacity(max_decoded_blocks: usize) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            shared: None,
            available_shards: None,
            raw_ranges: HashMap::new(),
            routers: HashMap::new(),
            shards: HashMap::new(),
            router_attr_blocks: HashMap::new(),
            router_admin_blocks: HashMap::new(),
            router_trigram_blocks: HashMap::new(),
            shard_attr_blocks: HashMap::new(),
            shard_post_pages: HashMap::new(),
            shard_ent_blocks: HashMap::new(),
            shard_addr_blocks: HashMap::new(),
            shard_admin_blocks: HashMap::new(),
            shard_admin_names: HashMap::new(),
            shard_macro_indices: HashMap::new(),
            shard_rgeo_tiles: HashMap::new(),
            shard_poi_tok_blocks: HashMap::new(),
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
            query_start_tick: 0,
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
            + self.router_trigram_blocks.len()
            + self.shard_attr_blocks.len()
            + self.shard_post_pages.len()
            + self.shard_ent_blocks.len()
            + self.shard_addr_blocks.len()
            + self.shard_rgeo_tiles.len()
            + self.shard_poi_tok_blocks.len()
            + self.tz_polys.len()
            + self.layer_features.len()
            + self.overlay_site_blocks.len()
            + self.overlay_term_blocks.len()
    }

    fn maybe_evict(&mut self) {
        self.evict_excess(true);
    }

    fn evict_excess(&mut self, protect_active_query: bool) {
        let total = self.leaf_block_count();
        if total <= self.max_decoded_blocks {
            return;
        }
        let guard = if protect_active_query {
            self.query_start_tick
        } else {
            u64::MAX
        };
        let mut ticks: Vec<u64> = Vec::with_capacity(total);
        macro_rules! push_evictable {
            ($map:expr) => {
                ticks.extend($map.values().map(|(t, _)| *t).filter(|&t| t <= guard));
            };
        }
        push_evictable!(self.router_attr_blocks);
        push_evictable!(self.router_admin_blocks);
        push_evictable!(self.router_trigram_blocks);
        push_evictable!(self.shard_attr_blocks);
        push_evictable!(self.shard_post_pages);
        push_evictable!(self.shard_ent_blocks);
        push_evictable!(self.shard_addr_blocks);
        push_evictable!(self.shard_rgeo_tiles);
        push_evictable!(self.shard_poi_tok_blocks);
        push_evictable!(self.tz_polys);
        push_evictable!(self.layer_features);
        push_evictable!(self.overlay_site_blocks);
        push_evictable!(self.overlay_term_blocks);
        if ticks.is_empty() {
            // Never evict blocks touched by the active Sans-I/O query; doing so
            // causes re-stepped queries whose working set exceeds `max_decoded_blocks`
            // (e.g. unfocused planet-wide autocomplete in WASM) to livelock.
            return;
        }
        let mid = ticks.len() / 2;
        ticks.select_nth_unstable(mid);
        let cutoff = ticks[mid];
        self.router_attr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.router_admin_blocks.retain(|_, (t, _)| *t > cutoff);
        self.router_trigram_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_attr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_post_pages.retain(|_, (t, _)| *t > cutoff);
        self.shard_ent_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_addr_blocks.retain(|_, (t, _)| *t > cutoff);
        self.shard_rgeo_tiles.retain(|_, (t, _)| *t > cutoff);
        self.shard_poi_tok_blocks.retain(|_, (t, _)| *t > cutoff);
        self.tz_polys.retain(|_, (t, _)| *t > cutoff);
        self.layer_features.retain(|_, (t, _)| *t > cutoff);
        self.overlay_site_blocks.retain(|_, (t, _)| *t > cutoff);
        self.overlay_term_blocks.retain(|_, (t, _)| *t > cutoff);
    }

    #[inline]
    fn record_cache_hit(&mut self) {
        self.cur_stats.cache_hits += 1;
        self.total_cache_hits += 1;
    }

    pub fn begin_query(&mut self) {
        self.evict_excess(false);
        self.query_start_tick = self.tick;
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
            self.insert_single_range(req, bytes);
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

    pub(super) fn any_cached_router(&self) -> Option<Arc<RouterRoot>> {
        self.routers.values().next().map(|(_, r)| Arc::clone(r))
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
        let root = Arc::new(RouterRoot::decode(
            &raw,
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
        let root = Arc::new(ShardRoot::decode(
            &raw,
            hdr.compression,
            hdr.root_offset + hdr.root_comp_len,
        )?);
        // TXS4 Boot Piggyback: if `admin_names_block` sits inside the same `0..probe_len`
        // buffer we just fetched, decode and cache it RIGHT NOW for 0 extra RTTs!
        if !root.admin_names_block.is_empty() {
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
        fetch_lru_shared!(
            self, router_attr_blocks, RouterAttr, path, bref, missing,
            |bytes| decode_attr_shard_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    pub(super) fn get_router_admin_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<RouterAdminRow>>>> {
        fetch_lru_shared!(
            self, router_admin_blocks, RouterAdmin, path, bref, missing,
            |bytes| decode_router_admin_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    /// TXR4 lazy global `ADMIN_TRIGRAM` block fetcher (fetched ONLY on char-0/1 typo misses!).
    pub(super) fn get_router_trigram_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TrigramRow>>>> {
        fetch_lru_shared!(
            self, router_trigram_blocks, RouterTrigram, path, bref, missing,
            |bytes| decode_trigram_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    pub(super) fn get_shard_attr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<AttrRow>>>> {
        let data_base = self
            .shards
            .get(path)
            .map(|(h, _)| h.root_offset + h.root_comp_len)
            .unwrap_or(0);
        fetch_lru_shared!(
            self, shard_attr_blocks, ShardAttr, path, bref, missing,
            |bytes| decode_attr_block(&decompress_block(bytes, comp, bref.raw_len as usize)?, data_base)
        )
    }

    /// TXS4 bucketed `POST` page fetcher (zero `POST_dir` in `ShardRoot`).
    pub(super) fn get_shard_post_page(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<PostPageLists>>> {
        fetch_lru_shared!(
            self, shard_post_pages, ShardPostPage, path, bref, missing,
            |bytes| decode_post_page(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    pub(super) fn get_shard_ent_block(
        &mut self,
        path: &str,
        comp: Compression,
        ef: EntFence,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgEntity>>>> {
        let bref = ef.block;
        fetch_lru_shared!(
            self, shard_ent_blocks, ShardEnt, path, bref, missing,
            |bytes| decode_ent_block(&decompress_block(bytes, comp, bref.raw_len as usize)?, ef.first_hilbert_id)
        )
    }

    /// TXS4 per-shard `POI_TOK` inverted distinctive-token block fetcher.
    pub(super) fn get_shard_poi_tok_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<PoiTokRow>>>> {
        fetch_lru_shared!(
            self, shard_poi_tok_blocks, ShardPoiTok, path, bref, missing,
            |bytes| decode_poi_tok_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    /// TXS4 category-tagged Hilbert `POIS` block fetcher (shares `shard_ent_blocks` cache by disjoint byte offset).
    pub(super) fn get_shard_poi_block(
        &mut self,
        path: &str,
        comp: Compression,
        pf: PoiFence,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgEntity>>>> {
        let bref = pf.block;
        fetch_lru_shared!(
            self, shard_ent_blocks, ShardEnt, path, bref, missing,
            |bytes| decode_poi_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    pub(super) fn get_shard_addr_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<TxgAddr>>>> {
        fetch_lru_shared!(
            self, shard_addr_blocks, ShardAddr, path, bref, missing,
            |bytes| decode_addr_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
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
        fetch_pinned_shared!(
            self, shard_admin_blocks, ShardAdmin, path, bref, missing,
            |bytes| decode_admin_block(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    /// TXS4 compact `ADMIN_NAMES` block cached directly as `Arc<Vec<TxgAdmin>>` (zero per-query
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
        fetch_pinned_shared!(
            self, shard_admin_names, ShardAdminNames, path, bref, missing,
            |bytes| Ok::<_, anyhow::Error>(admin_names_to_macros(decode_admin_names_block(
                &decompress_block(bytes, comp, bref.raw_len as usize)?,
            )?))
        )
    }

    /// Lazily build and cache an O(1) normalized-name index for a decoded `Arc<Vec<TxgAdmin>>`.
    pub(super) fn get_or_build_macro_index(
        &mut self,
        macros: &Arc<Vec<TxgAdmin>>,
    ) -> Arc<MacroAdminIndex> {
        let ptr_key = Arc::as_ptr(macros) as usize;
        if let Some((_, idx)) = self.shard_macro_indices.get(&ptr_key) {
            return Arc::clone(idx);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            if let Some(idx) = sh.get_macro_index(ptr_key) {
                self.shard_macro_indices
                    .insert(ptr_key, (Arc::clone(macros), Arc::clone(&idx)));
                return idx;
            }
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
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(ref sh) = self.shared {
            sh.put_macro_index(ptr_key, Arc::clone(macros), Arc::clone(&idx));
        }
        self.shard_macro_indices
            .insert(ptr_key, (Arc::clone(macros), Arc::clone(&idx)));
        idx
    }

    /// TXS4 Hilbert `RGEO` spatial reverse tile fetcher.
    pub(super) fn get_shard_rgeo_tile(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<RgeoTile>>> {
        fetch_lru_shared!(
            self, shard_rgeo_tiles, ShardRgeo, path, bref, missing,
            |bytes| decode_rgeo_tile(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
    }

    pub(crate) fn ensure_tz_root(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<TzRoot>>> {
        let _ = TZ_HEADER_SIZE;
        fetch_probed_root!(
            self, tz_roots, path, TZ_INITIAL_PROBE_BYTES, missing,
            |probe| decode_tz_header(&probe).map(|(c, blk)| (blk.offset, blk.comp_len, (c, blk.raw_len))),
            |bytes, hdr| decode_tz_root(hdr.0, bytes, hdr.1)
        )
    }

    pub(crate) fn get_tz_poly(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<geo::Polygon<f64>>>> {
        fetch_lru_local!(
            self, tz_polys, path, bref, missing,
            |bytes| decode_tz_polygon(&decompress_block(bytes, comp, bref.raw_len as usize)?)
        )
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
        let key = BlockKey::new(path, bref);
        if let Some(v) = self.tz_tzifs.get(&key).map(Arc::clone) {
            self.record_cache_hit();
            return Ok(Some(v));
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
        fetch_probed_root!(
            self, layer_roots, path, LAYER_INITIAL_PROBE_BYTES, missing,
            |probe| decode_layer_header(&probe)
                .map(|(c, _, cl, rl)| (crate::layer::LAYER_HEADER_SIZE as u64, cl, (c, rl))),
            |bytes, hdr| decode_layer_root(bytes, hdr.0, hdr.1 as usize)
        )
    }

    pub(crate) fn get_layer_feature(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<DecodedLayerFeature>>> {
        fetch_lru_local!(
            self, layer_features, path, bref, missing,
            |bytes| decode_feature_block(bytes, comp, bref.raw_len as usize)
        )
    }

    pub(crate) fn ensure_overlay(
        &mut self,
        path: &str,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<OverlayRoot>>> {
        fetch_probed_root!(
            self, overlay_roots, path, OVERLAY_INITIAL_PROBE_BYTES, missing,
            |probe| decode_overlay_header(&probe)
                .map(|(c, _, cl, rl)| (OVERLAY_HEADER_SIZE as u64, cl, (c, rl))),
            |bytes, hdr| decode_overlay_root(bytes, hdr.0, hdr.1 as usize)
        )
    }

    pub(crate) fn get_overlay_site_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<OverlaySite>>>> {
        fetch_lru_local!(
            self, overlay_site_blocks, path, bref, missing,
            |bytes| decode_overlay_site_block(bytes, comp, bref.raw_len as usize)
        )
    }

    pub(crate) fn get_overlay_term_block(
        &mut self,
        path: &str,
        comp: Compression,
        bref: BlockRef,
        missing: &mut Vec<RangeReq>,
    ) -> Result<Option<Arc<Vec<OverlayTermRow>>>> {
        fetch_lru_local!(
            self, overlay_term_blocks, path, bref, missing,
            |bytes| decode_overlay_term_block(bytes, comp, bref.raw_len as usize)
        )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_query_blocks_are_never_evicted_mid_query() {
        let mut cache = TxgCache::with_capacity(64);
        // Populate 40 blocks in query 1.
        cache.begin_query();
        for i in 0..40u64 {
            let t = cache.next_tick();
            cache.shard_ent_blocks.insert(
                BlockKey {
                    path: "q1.txg".to_string(),
                    offset: i * 100,
                    len: 64,
                },
                (t, Arc::new(Vec::new())),
            );
            cache.maybe_evict();
        }
        assert_eq!(cache.leaf_block_count(), 40);

        // Query 2 touches 90 blocks (> capacity 64): prior-query blocks may be evicted,
        // but none of Query 2's own 90 blocks may ever be evicted mid-query.
        cache.begin_query();
        for i in 0..90u64 {
            let t = cache.next_tick();
            cache.shard_ent_blocks.insert(
                BlockKey {
                    path: "q2.txg".to_string(),
                    offset: i * 100,
                    len: 64,
                },
                (t, Arc::new(Vec::new())),
            );
            cache.maybe_evict();
        }
        let q2_present = cache
            .shard_ent_blocks
            .keys()
            .filter(|k| k.path == "q2.txg")
            .count();
        assert_eq!(q2_present, 90);

        // Starting query 3 reclaims the overshoot from query 2 cleanly.
        cache.begin_query();
        assert!(cache.leaf_block_count() <= 64);
    }
}
