//! Process-wide zero-syscall `MmapRangeSource`, 16-shard concurrent `SharedBlockCache`,
//! and thread-safe [`TxgLocalEngine`] for local server, batch, MCP, and FFI workloads.

#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashMap;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Result, anyhow, bail};
use memmap2::Mmap;

use crate::RangeSource;
use crate::format::{
    AttrRow, AttrShardRow, RouterAdminRow, RouterHeader, RouterRoot, ShardHeader, ShardRoot,
    TxgAddr, TxgAdmin, TxgEntity,
};
use crate::query::{
    MacroAdminIndex, RangeReq, TxgCache, TxgNearbyRequest, TxgNearbyResponse, TxgQueryOptions,
    TxgReverseResponse, TxgSearchResponse, TxgStructuredQuery, TxgStructuredResponse, TxgTarget,
    TxgVerifyResponse, run_sync, search_sync, step_autocomplete, step_nearby, step_reverse,
    step_structured, step_verify,
};
use crate::tz::{TxgTimezoneResponse, step_timezone};
use crate::v4::{PoiTokRow, RgeoTile, TrigramRow};

/// Process-wide `mmap` `RangeSource`: opens & maps each `.txg` file ONCE across all threads
/// (`<= 129` FDs total globally, zero per-query `File::open`/`fstat`/`seek` syscalls!).
pub struct MmapRangeSource {
    base_dir: PathBuf,
    maps: RwLock<HashMap<PathBuf, Arc<Mmap>>>,
}

impl MmapRangeSource {
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        Self {
            base_dir: base_dir.as_ref().to_path_buf(),
            maps: RwLock::new(HashMap::new()),
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    fn resolve_path(&self, req_path: &str) -> PathBuf {
        let p = Path::new(req_path);
        if p.is_absolute() {
            p.to_path_buf()
        } else if self.base_dir.is_file() {
            self.base_dir.clone()
        } else {
            self.base_dir.join(p)
        }
    }

    fn get_or_map(&self, full: &Path) -> Result<Arc<Mmap>> {
        if let Ok(guard) = self.maps.read() {
            if let Some(m) = guard.get(full) {
                return Ok(Arc::clone(m));
            }
        }
        let file = File::open(full)
            .map_err(|e| anyhow!("failed to open TXG archive {}: {e}", full.display()))?;
        // Safety: TXG archives are immutable read-only files (atomic rename on update).
        let mmap = Arc::new(
            unsafe { Mmap::map(&file) }
                .map_err(|e| anyhow!("failed to mmap TXG archive {}: {e}", full.display()))?,
        );
        if let Ok(mut guard) = self.maps.write() {
            let entry = guard
                .entry(full.to_path_buf())
                .or_insert_with(|| Arc::clone(&mmap));
            return Ok(Arc::clone(entry));
        }
        Ok(mmap)
    }

    /// Number of currently memory-mapped `.txg` files.
    pub fn mapped_file_count(&self) -> usize {
        self.maps.read().map(|g| g.len()).unwrap_or(0)
    }
}

impl RangeSource for MmapRangeSource {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(reqs.len());
        for req in reqs {
            let full = self.resolve_path(&req.path);
            let mmap = self.get_or_map(&full)?;
            let file_len = mmap.len() as u64;
            if req.offset >= file_len {
                bail!(
                    "range offset {} beyond EOF {} in {}",
                    req.offset,
                    file_len,
                    full.display()
                );
            }
            let avail = (file_len - req.offset) as usize;
            let to_read = if req.clamp_eof {
                avail.min(req.len as usize)
            } else {
                if avail < req.len as usize {
                    bail!(
                        "range {}..{} exceeds EOF {} in {}",
                        req.offset,
                        req.offset + req.len as u64,
                        file_len,
                        full.display()
                    );
                }
                req.len as usize
            };
            let s = req.offset as usize;
            out.push(mmap[s..s + to_read].to_vec());
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// 16-Shard Concurrent Shared Block Cache (Shared Across All Worker Threads)
// ---------------------------------------------------------------------------

const NUM_CACHE_SHARDS: usize = 16;
const DEFAULT_MAX_BLOCKS_PER_SHARD: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SharedBlockKey {
    pub path: String,
    pub offset: u64,
    pub len: u32,
}

#[derive(Clone)]
pub(crate) enum SharedDecodedBlock {
    RouterAttr(Arc<Vec<AttrShardRow>>),
    RouterAdmin(Arc<Vec<RouterAdminRow>>),
    RouterTrigram(Arc<Vec<TrigramRow>>),
    ShardAttr(Arc<Vec<AttrRow>>),
    ShardPostPage(Arc<Vec<Vec<(u64, u32)>>>),
    ShardEnt(Arc<Vec<TxgEntity>>),
    ShardAddr(Arc<Vec<TxgAddr>>),
    ShardAdmin(Arc<Vec<TxgAdmin>>),
    ShardAdminNames(Arc<Vec<TxgAdmin>>),
    ShardRgeo(Arc<RgeoTile>),
    ShardPoiTok(Arc<Vec<PoiTokRow>>),
}

#[derive(Default)]
struct CacheBucket {
    blocks: HashMap<SharedBlockKey, SharedDecodedBlock>,
}

type CachedMacroIndex = (Arc<Vec<TxgAdmin>>, Arc<MacroAdminIndex>);

/// Process-wide concurrent `Arc<T>` decoded-block cache sharded into 16 `RwLock` buckets
/// so 16+ worker threads share decoded roots, admins, and leaf blocks with near-zero contention.
pub struct SharedBlockCache {
    routers: RwLock<HashMap<String, (RouterHeader, Arc<RouterRoot>)>>,
    shards: RwLock<HashMap<String, (ShardHeader, Arc<ShardRoot>)>>,
    macro_indices: RwLock<HashMap<usize, CachedMacroIndex>>,
    buckets: [RwLock<CacheBucket>; NUM_CACHE_SHARDS],
    max_per_bucket: usize,
}

impl Default for SharedBlockCache {
    fn default() -> Self {
        Self::with_capacity(NUM_CACHE_SHARDS * DEFAULT_MAX_BLOCKS_PER_SHARD)
    }
}

impl SharedBlockCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(total_blocks: usize) -> Self {
        let max_per_bucket = (total_blocks / NUM_CACHE_SHARDS).max(64);
        Self {
            routers: RwLock::new(HashMap::new()),
            shards: RwLock::new(HashMap::new()),
            macro_indices: RwLock::new(HashMap::new()),
            buckets: std::array::from_fn(|_| RwLock::new(CacheBucket::default())),
            max_per_bucket,
        }
    }

    pub(crate) fn get_macro_index(&self, ptr_key: usize) -> Option<Arc<MacroAdminIndex>> {
        self.macro_indices
            .read()
            .ok()
            .and_then(|g| g.get(&ptr_key).map(|(_, idx)| Arc::clone(idx)))
    }

    pub(crate) fn put_macro_index(
        &self,
        ptr_key: usize,
        macros: Arc<Vec<TxgAdmin>>,
        idx: Arc<MacroAdminIndex>,
    ) {
        if let Ok(mut g) = self.macro_indices.write() {
            g.entry(ptr_key).or_insert((macros, idx));
        }
    }

    #[inline]
    fn bucket_idx(key: &SharedBlockKey) -> usize {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut h);
        (h.finish() as usize) & (NUM_CACHE_SHARDS - 1)
    }

    pub(crate) fn get_router(&self, path: &str) -> Option<(RouterHeader, Arc<RouterRoot>)> {
        self.routers
            .read()
            .ok()
            .and_then(|g| g.get(path).map(|(h, r)| (h.clone(), Arc::clone(r))))
    }

    pub(crate) fn put_router(&self, path: String, hdr: RouterHeader, root: Arc<RouterRoot>) {
        if let Ok(mut g) = self.routers.write() {
            g.insert(path, (hdr, root));
        }
    }

    pub(crate) fn get_shard(&self, path: &str) -> Option<(ShardHeader, Arc<ShardRoot>)> {
        self.shards
            .read()
            .ok()
            .and_then(|g| g.get(path).map(|(h, r)| (h.clone(), Arc::clone(r))))
    }

    pub(crate) fn put_shard(&self, path: String, hdr: ShardHeader, root: Arc<ShardRoot>) {
        if let Ok(mut g) = self.shards.write() {
            g.insert(path, (hdr, root));
        }
    }

    pub(crate) fn get_block(&self, key: &SharedBlockKey) -> Option<SharedDecodedBlock> {
        let idx = Self::bucket_idx(key);
        self.buckets[idx]
            .read()
            .ok()
            .and_then(|g| g.blocks.get(key).cloned())
    }

    pub(crate) fn put_block(&self, key: SharedBlockKey, val: SharedDecodedBlock) {
        let idx = Self::bucket_idx(&key);
        if let Ok(mut g) = self.buckets[idx].write() {
            if g.blocks.len() >= self.max_per_bucket {
                // Keep pinned macro admin & admin_names blocks, clear half of leaf entries.
                let mut drop_budget = g.blocks.len() / 2;
                g.blocks.retain(|_, v| {
                    if drop_budget == 0 {
                        return true;
                    }
                    let pinned = matches!(
                        v,
                        SharedDecodedBlock::ShardAdmin(_) | SharedDecodedBlock::ShardAdminNames(_)
                    );
                    if pinned {
                        true
                    } else {
                        drop_budget -= 1;
                        false
                    }
                });
            }
            g.blocks.insert(key, val);
        }
    }

    pub fn cached_blocks(&self) -> usize {
        self.buckets
            .iter()
            .map(|b| b.read().map(|g| g.blocks.len()).unwrap_or(0))
            .sum()
    }
}

// ---------------------------------------------------------------------------
// Thread-Safe `TxgLocalEngine` (Drop-in Engine for Serve, Batch, MCP, FFI)
// ---------------------------------------------------------------------------

/// High-throughput, thread-safe local `mmap` TXG engine (reads TXG v2 & TXG v3,
/// Deflate & LZ4, sharing 1 `Mmap` FD per shard and 16-shard `Arc<T>` block cache across threads).
#[derive(Clone)]
pub struct TxgLocalEngine {
    target: TxgTarget,
    source: Arc<MmapRangeSource>,
    shared: Arc<SharedBlockCache>,
    available_shards: Option<Arc<std::collections::HashSet<String>>>,
    overlay_paths: Arc<Vec<String>>,
    tz_path: Option<String>,
}

impl TxgLocalEngine {
    /// Open a local TXG directory (`router.txg` + `shards/*.txg`, or a single `shards/<id>.txg`)
    /// or a standalone single `.txg` file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if !p.exists() {
            bail!("TXG path does not exist: {}", p.display());
        }
        let mut available_shards: Option<Arc<std::collections::HashSet<String>>> = None;
        let (base_dir, target) = if p.is_file() {
            let fname = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let dir = p.parent().unwrap_or(Path::new(".")).to_path_buf();
            let tgt = if fname == "router.txg" {
                let local_shards = scan_local_txg_shards(&dir);
                if !local_shards.is_empty() {
                    available_shards = Some(Arc::new(local_shards.into_iter().collect()));
                }
                TxgTarget::Routed {
                    router_path: fname,
                }
            } else {
                TxgTarget::SingleShard { shard_path: fname }
            };
            (dir, tgt)
        } else {
            let router = p.join("router.txg");
            let mut local_shards = scan_local_txg_shards(p);
            if router.is_file() {
                if !local_shards.is_empty() {
                    available_shards = Some(Arc::new(local_shards.into_iter().collect()));
                }
                (
                    p.to_path_buf(),
                    TxgTarget::Routed {
                        router_path: "router.txg".to_string(),
                    },
                )
            } else if local_shards.len() == 1 {
                (
                    p.to_path_buf(),
                    TxgTarget::SingleShard {
                        shard_path: local_shards.pop().unwrap(),
                    },
                )
            } else {
                bail!("TXG directory {} missing router.txg", p.display());
            }
        };
        let tz_path = base_dir
            .join("tz.txg")
            .is_file()
            .then(|| "tz.txg".to_string());
        Ok(Self {
            target,
            source: Arc::new(MmapRangeSource::new(base_dir)),
            shared: Arc::new(SharedBlockCache::new()),
            available_shards,
            overlay_paths: Arc::new(Vec::new()),
            tz_path,
        })
    }

    pub fn with_overlays(mut self, paths: Vec<String>) -> Self {
        self.overlay_paths = Arc::new(paths);
        self
    }

    pub fn with_tz_path(mut self, tz_path: Option<String>) -> Self {
        if let Some(p) = tz_path {
            self.tz_path = Some(p);
        }
        self
    }

    pub fn has_timezone(&self) -> bool {
        self.tz_path.is_some()
    }

    pub fn target(&self) -> &TxgTarget {
        &self.target
    }

    pub fn source(&self) -> &Arc<MmapRangeSource> {
        &self.source
    }

    pub fn shared_cache(&self) -> &Arc<SharedBlockCache> {
        &self.shared
    }

    pub fn make_cache(&self) -> TxgCache {
        let mut c = TxgCache::with_shared(Arc::clone(&self.shared));
        if let Some(ref set) = self.available_shards {
            c.set_available_shards(Arc::clone(set));
        }
        for p in self.overlay_paths.iter() {
            c.add_overlay_path(p.clone());
        }
        c
    }

    pub fn search_with_cache(
        &self,
        cache: &mut TxgCache,
        query: &str,
        opts: &TxgQueryOptions,
    ) -> Result<TxgSearchResponse> {
        search_sync(cache, self.source.as_ref(), &self.target, query, opts)
    }

    /// Pre-warm `router.txg` (or single shard root) into the shared cache at startup.
    pub fn warm_router(&self) -> Result<(usize, u8)> {
        let mut cache = self.make_cache();
        match &self.target {
            TxgTarget::Routed { router_path } => {
                let r = run_sync(&mut cache, self.source.as_ref(), |c| {
                    let mut m = Vec::new();
                    match c.ensure_router_pub(router_path, &mut m)? {
                        Some(root) => Ok(crate::query::Step::Done(root)),
                        None => Ok(crate::query::Step::NeedRanges(m)),
                    }
                })?;
                let count = match &self.available_shards {
                    Some(set) => r.shards.iter().filter(|s| set.contains(&s.rel_path)).count(),
                    None => r.shards.len(),
                };
                Ok((count, r.version))
            }
            TxgTarget::SingleShard { shard_path } => {
                let s = run_sync(&mut cache, self.source.as_ref(), |c| {
                    let mut m = Vec::new();
                    match c.ensure_shard_pub(shard_path, None, &mut m)? {
                        Some(root) => Ok(crate::query::Step::Done(root)),
                        None => Ok(crate::query::Step::NeedRanges(m)),
                    }
                })?;
                Ok((1, s.version))
            }
        }
    }

    pub fn search(&self, query: &str, opts: &TxgQueryOptions) -> Result<TxgSearchResponse> {
        let mut cache = self.make_cache();
        search_sync(&mut cache, self.source.as_ref(), &self.target, query, opts)
    }

    pub fn reverse(&self, lat: f64, lon: f64, limit: usize) -> Result<TxgReverseResponse> {
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_reverse(&self.target, c, lat, lon, limit)
        })
    }

    pub fn autocomplete(&self, prefix: &str, opts: &TxgQueryOptions) -> Result<TxgSearchResponse> {
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_autocomplete(&self.target, c, prefix, opts)
        })
    }

    pub fn verify(&self, query: &str, opts: &TxgQueryOptions) -> Result<TxgVerifyResponse> {
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_verify(&self.target, c, query, opts)
        })
    }

    pub fn structured(
        &self,
        sq: &TxgStructuredQuery,
        opts: &TxgQueryOptions,
    ) -> Result<TxgStructuredResponse> {
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_structured(&self.target, c, sq, opts)
        })
    }

    pub fn nearby(&self, req: &TxgNearbyRequest) -> Result<TxgNearbyResponse> {
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_nearby(&self.target, c, req)
        })
    }

    /// Offline IANA timezone lookup backed by a sibling or attached `tz.txg` archive.
    pub fn timezone(
        &self,
        lat: f64,
        lon: f64,
        unix_ts: Option<i64>,
    ) -> Result<TxgTimezoneResponse> {
        let Some(tz_path) = self.tz_path.as_deref() else {
            bail!("no tz.txg archive attached to TXG directory");
        };
        let ts = unix_ts.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        });
        let mut cache = self.make_cache();
        run_sync(&mut cache, self.source.as_ref(), |c| {
            step_timezone(tz_path, c, lat, lon, ts)
        })
    }
}

fn scan_local_txg_shards(dir: &Path) -> Vec<String> {
    let shards_dir = dir.join("shards");
    let Ok(entries) = std::fs::read_dir(&shards_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("txg"))
            {
                let name = p.file_name()?.to_string_lossy().into_owned();
                Some(format!("shards/{name}"))
            } else {
                None
            }
        })
        .collect();
    out.sort();
    out
}
