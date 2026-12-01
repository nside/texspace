use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use texspace_index::{
    GeoIpMetadata, GeoIpReader, GeoIpResult, IndexReader, OsmDeltaMetadata, OsmDeltaStore,
    RouterReader, ShardDescriptor, TimezoneMetadata, TimezoneReader, TimezoneResult,
};
use texspace_ingest::{Layer, Source};
use texspace_spatial::haversine_meters;
use texspace_text::{extract_sub_premise, normalize_attribute, parse_direct_coordinate, tokenize};

use crate::{
    execute_autocomplete, execute_query, execute_reverse, extract_apn_candidates, ExplainTrace,
    QueryOptions, QueryTimingsMs, ReverseOptions, ReverseResponse, ReverseResult, SearchResponse,
    SearchResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
    ino: u64,
}

fn file_fingerprint(path: &Path) -> FileFingerprint {
    match std::fs::metadata(path) {
        Ok(m) => {
            #[cfg(unix)]
            let ino = {
                use std::os::unix::fs::MetadataExt;
                m.ino()
            };
            #[cfg(not(unix))]
            let ino = 0u64;
            FileFingerprint {
                len: m.len(),
                modified: m.modified().ok(),
                ino,
            }
        }
        Err(_) => FileFingerprint {
            len: 0,
            modified: None,
            ino: 0,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReaderCacheKey {
    core_path: PathBuf,
    parcels_path: Option<PathBuf>,
}

/// Maximum open shard handles kept warm per worker thread (bounds FD & RSS usage at 300+ global shards).
const MAX_OPEN_SHARDS_PER_THREAD: usize = 24;

struct CachedRouter {
    fp: FileFingerprint,
    reader: RouterReader,
}

struct CachedReader {
    core_fp: FileFingerprint,
    parcels_fp: Option<FileFingerprint>,
    last_used: u64,
    reader: IndexReader,
}

struct CachedGeoIp {
    fp: FileFingerprint,
    reader: GeoIpReader,
}

struct CachedTimezone {
    fp: FileFingerprint,
    reader: TimezoneReader,
}

struct CachedTombstones {
    fp: FileFingerprint,
    tombstones: HashSet<String>,
}

thread_local! {
    static THREAD_ROUTERS: RefCell<HashMap<PathBuf, CachedRouter>> = RefCell::new(HashMap::new());
    static THREAD_READERS: RefCell<(u64, HashMap<ReaderCacheKey, CachedReader>)> =
        RefCell::new((0, HashMap::new()));
    static THREAD_GEOIP: RefCell<HashMap<PathBuf, CachedGeoIp>> = RefCell::new(HashMap::new());
    static THREAD_TIMEZONE: RefCell<HashMap<PathBuf, CachedTimezone>> = RefCell::new(HashMap::new());
    static THREAD_TOMBSTONES: RefCell<HashMap<PathBuf, CachedTombstones>> =
        RefCell::new(HashMap::new());
}

/// Borrow a warm, thread-local persistent `TimezoneReader` (auto-reopening if `tz.db` changed).
pub(crate) fn with_cached_timezone<T>(
    tz_path: &Path,
    f: impl FnOnce(&TimezoneReader) -> Result<T>,
) -> Result<T> {
    let fp = file_fingerprint(tz_path);
    THREAD_TIMEZONE.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_open = match map.get(tz_path) {
            Some(entry) => entry.fp != fp,
            None => true,
        };
        if needs_open {
            let reader = TimezoneReader::open(tz_path)?;
            map.insert(tz_path.to_path_buf(), CachedTimezone { fp, reader });
        }
        let entry = map.get(tz_path).expect("timezone reader just inserted");
        f(&entry.reader)
    })
}

fn with_cached_tombstones<T>(delta_path: &Path, f: impl FnOnce(&HashSet<String>) -> T) -> T {
    let fp = file_fingerprint(delta_path);
    THREAD_TOMBSTONES.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_load = match map.get(delta_path) {
            Some(entry) => entry.fp != fp,
            None => true,
        };
        if needs_load {
            let tombstones = if fp.len > 0 {
                OsmDeltaStore::read_tombstones(delta_path).unwrap_or_default()
            } else {
                HashSet::new()
            };
            map.insert(
                delta_path.to_path_buf(),
                CachedTombstones { fp, tombstones },
            );
        }
        let entry = map.get(delta_path).expect("tombstones just inserted");
        f(&entry.tombstones)
    })
}

/// Borrow a warm, thread-local persistent `GeoIpReader` (auto-reopening if `geoip.db` changed).
pub(crate) fn with_cached_geoip<T>(
    geoip_path: &Path,
    f: impl FnOnce(&GeoIpReader) -> Result<T>,
) -> Result<T> {
    let fp = file_fingerprint(geoip_path);
    THREAD_GEOIP.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_open = match map.get(geoip_path) {
            Some(entry) => entry.fp != fp,
            None => true,
        };
        if needs_open {
            let reader = GeoIpReader::open(geoip_path)?;
            map.insert(geoip_path.to_path_buf(), CachedGeoIp { fp, reader });
        }
        let entry = map.get(geoip_path).expect("geoip reader just inserted");
        f(&entry.reader)
    })
}

/// Borrow a warm, thread-local persistent `RouterReader` (auto-reopening if the underlying file changed).
pub(crate) fn with_cached_router<T>(
    router_path: &Path,
    f: impl FnOnce(&RouterReader) -> Result<T>,
) -> Result<T> {
    let fp = file_fingerprint(router_path);
    THREAD_ROUTERS.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_open = match map.get(router_path) {
            Some(entry) => entry.fp != fp,
            None => true,
        };
        if needs_open {
            let reader = RouterReader::open(router_path)?;
            map.insert(router_path.to_path_buf(), CachedRouter { fp, reader });
        }
        let entry = map.get(router_path).expect("router just inserted");
        f(&entry.reader)
    })
}

/// Borrow a warm, thread-local LRU-bounded `IndexReader` (with its mmap, prepared statements,
/// and in-memory attribute/trigram/WOF caches preserved across queries on this thread).
pub(crate) fn with_cached_reader<T>(
    core_path: &Path,
    parcels_path: Option<&Path>,
    f: impl FnOnce(&IndexReader) -> Result<T>,
) -> Result<T> {
    with_cached_reader_budget(core_path, parcels_path, false, f)
}

pub(crate) fn with_cached_reader_budget<T>(
    core_path: &Path,
    parcels_path: Option<&Path>,
    compact_budget: bool,
    f: impl FnOnce(&IndexReader) -> Result<T>,
) -> Result<T> {
    let key = ReaderCacheKey {
        core_path: core_path.to_path_buf(),
        parcels_path: parcels_path.map(Path::to_path_buf),
    };
    let core_fp = file_fingerprint(core_path);
    let parcels_fp = parcels_path.map(file_fingerprint);
    THREAD_READERS.with(|cell| {
        let mut guard = cell.borrow_mut();
        guard.0 = guard.0.wrapping_add(1);
        let tick = guard.0;
        let map = &mut guard.1;

        let needs_open = match map.get(&key) {
            Some(entry) => entry.core_fp != core_fp || entry.parcels_fp != parcels_fp,
            None => true,
        };
        if needs_open {
            // Bounded LRU eviction: never exceed `MAX_OPEN_SHARDS_PER_THREAD` open SQLite handles.
            if !map.contains_key(&key) && map.len() >= MAX_OPEN_SHARDS_PER_THREAD {
                if let Some(evict_key) = map
                    .iter()
                    .min_by_key(|(_, v)| v.last_used)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&evict_key);
                }
            }
            let reader = if compact_budget {
                // Planet-scale budget: 512 MB mmap + 16 MB cache per shard keeps 24 open shards compact.
                IndexReader::open_with_budget(core_path, parcels_path, 536_870_912, 16_384)?
            } else {
                IndexReader::open_with_parcels(core_path, parcels_path)?
            };
            map.insert(
                key.clone(),
                CachedReader {
                    core_fp,
                    parcels_fp,
                    last_used: tick,
                    reader,
                },
            );
        } else if let Some(entry) = map.get_mut(&key) {
            entry.last_used = tick;
        }
        let entry = map.get(&key).expect("reader just inserted");
        f(&entry.reader)
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayDescriptor {
    pub name: String,
    pub path: PathBuf,
    pub entities: i64,
    pub attributes: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineMetadata {
    pub engine: String,
    pub version: String,
    pub mode: String,
    pub router_schema_version: Option<String>,
    pub total_entities: i64,
    pub total_attributes: i64,
    pub total_parcels: i64,
    pub shards: Vec<ShardDescriptor>,
    pub overlays: Vec<OverlayDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geoip: Option<GeoIpMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<TimezoneMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_delta: Option<OsmDeltaMetadata>,
    pub ranking_profiles: Vec<String>,
}

#[derive(Clone, Debug)]
enum EngineInner {
    Single {
        core_path: PathBuf,
        parcels_path: Option<PathBuf>,
        name: String,
        meta_entities: i64,
        meta_attributes: i64,
        meta_parcels: i64,
        bbox: (f64, f64, f64, f64),
    },
    Partitioned {
        router_path: PathBuf,
        router_schema_version: Option<String>,
        shards: Vec<ShardDescriptor>,
    },
    /// Router-less multi-pack mode for mobile & edge apps (`world_base.db` + 0..N downloaded metro packs).
    MultiPack {
        shards: Vec<ShardDescriptor>,
    },
}

/// Unified, `Clone + Send + Sync` query handle backed by a persistent thread-local SQLite
/// reader pool + hot in-memory attribute/trigram/WOF caches.
///
/// Transparently operates on:
///   - a single SQLite index (`core.db` + optional sibling `parcels.db` & `buildings.db`), OR
///   - a horizontally partitioned directory (`router.db` v1/v2 + `shards/*/core.db`),
///   - plus zero or more pluggable private overlay shards (`--overlay custom.db`).
#[derive(Clone, Debug)]
pub struct TexspaceEngine {
    inner: EngineInner,
    overlays: Vec<OverlayDescriptor>,
    geoip: Option<GeoIpMetadata>,
    timezone: Option<TimezoneMetadata>,
    delta_path: Option<PathBuf>,
}

impl TexspaceEngine {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_overlays(path, &[])
    }

    /// Open 1..N standalone SQLite packs (e.g. `world_base.db` + downloaded mobile metro packs)
    /// without requiring a `router.db`. Ideal for iOS / Android apps where users dynamically
    /// add or remove offline regional packs.
    pub fn open_packs(pack_paths: &[PathBuf]) -> Result<Self> {
        Self::open_packs_with_overlays(pack_paths, &[])
    }

    pub fn open_packs_with_overlays(
        pack_paths: &[PathBuf],
        overlay_paths: &[PathBuf],
    ) -> Result<Self> {
        if pack_paths.is_empty() {
            anyhow::bail!("open_packs requires at least one SQLite pack path");
        }
        if pack_paths.len() == 1 {
            return Self::open_with_overlays(&pack_paths[0], overlay_paths);
        }
        let mut shards = Vec::with_capacity(pack_paths.len());
        for (idx, p) in pack_paths.iter().enumerate() {
            let core_abs = std::fs::canonicalize(p)
                .with_context(|| format!("resolving mobile pack {}", p.display()))?;
            let (name, ents, attrs, parcs, bbox) =
                with_cached_reader_budget(&core_abs, None, true, |reader| {
                    let meta = reader.read_meta().unwrap_or_default();
                    let name = meta
                        .get("pack_id")
                        .cloned()
                        .unwrap_or_else(|| {
                            core_abs
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("pack")
                                .to_string()
                        });
                    let ents = meta
                        .get("entities")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let attrs = meta
                        .get("attributes")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let parcs = meta
                        .get("parcels")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let min_la = meta
                        .get("min_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-90.0);
                    let min_lo = meta
                        .get("min_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-180.0);
                    let max_la = meta
                        .get("max_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(90.0);
                    let max_lo = meta
                        .get("max_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(180.0);
                    Ok((name, ents, attrs, parcs, (min_la, min_lo, max_la, max_lo)))
                })?;
            shards.push(ShardDescriptor {
                shard_id: idx as u32,
                name,
                core_path: core_abs,
                parcels_path: None,
                min_lat: bbox.0,
                min_lon: bbox.1,
                max_lat: bbox.2,
                max_lon: bbox.3,
                entities: ents,
                attributes: attrs,
                parcels: parcs,
            });
        }
        let auto_geoip = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("geoip.db"))
            .filter(|p| p.exists());
        let auto_tz = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("tz.db"))
            .filter(|p| p.exists());
        let auto_delta = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("osm_delta.db"));
        let mut engine = Self {
            inner: EngineInner::MultiPack { shards },
            overlays: Vec::new(),
            geoip: None,
            timezone: None,
            delta_path: auto_delta,
        };
        if let Some(gp) = auto_geoip {
            let _ = engine.attach_geoip(&gp);
        }
        if let Some(tp) = auto_tz {
            let _ = engine.attach_timezone(&tp);
        }
        for ov in overlay_paths {
            engine.attach_overlay(ov)?;
        }
        Ok(engine)
    }

    pub fn open_with_overlays(path: &Path, overlay_paths: &[PathBuf]) -> Result<Self> {
        if path.is_dir() && RouterReader::resolve_router_path(path).is_none() {
            // Auto-detect mobile pack directory containing loose `*.db` files (e.g. `world_base.db` + `sf_bay.db`).
            let mut pack_files: Vec<PathBuf> = std::fs::read_dir(path)
                .with_context(|| format!("reading pack directory {}", path.display()))?
                .filter_map(|e| e.ok().map(|de| de.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension().and_then(|s| s.to_str()) == Some("db")
                        && !matches!(
                            p.file_name().and_then(|s| s.to_str()),
                            Some("router.db" | "parcels.db" | "buildings.db" | "geoip.db" | "tz.db" | "osm_delta.db")
                        )
                })
                .collect();
            pack_files.sort();
            if !pack_files.is_empty() {
                return Self::open_packs_with_overlays(&pack_files, overlay_paths);
            }
        }

        let inner = if let Some(router_path) = RouterReader::resolve_router_path(path) {
            let router_abs =
                std::fs::canonicalize(&router_path).unwrap_or_else(|_| router_path.clone());
            let (shards, router_schema_version) = with_cached_router(&router_abs, |router| {
                let meta = router.read_meta().unwrap_or_default();
                Ok((
                    router.shards().to_vec(),
                    meta.get("schema_version").cloned(),
                ))
            })?;
            EngineInner::Partitioned {
                router_path: router_abs,
                router_schema_version,
                shards,
            }
        } else {
            let core_abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let parcels_path = core_abs
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|&n| n == "core.db")
                .and_then(|_| core_abs.parent().map(|d| d.join("parcels.db")))
                .filter(|p| p.exists());
            let (meta_entities, meta_attributes, meta_parcels, bbox) =
                with_cached_reader(&core_abs, parcels_path.as_deref(), |reader| {
                    let meta = reader.read_meta().unwrap_or_default();
                    let ents = meta
                        .get("entities")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let attrs = meta
                        .get("attributes")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let parcs = meta
                        .get("parcels")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let min_la = meta
                        .get("min_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-90.0);
                    let min_lo = meta
                        .get("min_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-180.0);
                    let max_la = meta
                        .get("max_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(90.0);
                    let max_lo = meta
                        .get("max_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(180.0);
                    Ok((ents, attrs, parcs, (min_la, min_lo, max_la, max_lo)))
                })?;
            let name = core_abs
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("single")
                .to_string();
            EngineInner::Single {
                core_path: core_abs,
                parcels_path,
                name,
                meta_entities,
                meta_attributes,
                meta_parcels,
                bbox,
            }
        };

        // Auto-discover sibling `geoip.db` and `osm_delta.db` next to `router.db` or `core.db`.
        // Note: `delta_path` is watched dynamically so `osm_delta.db` created or swapped at
        // runtime by `texspace sync-osm` / `apply-osc` hot-reloads with zero server restart!
        let base_dir = if path.is_dir() {
            Some(path.to_path_buf())
        } else {
            path.parent().map(Path::to_path_buf)
        };
        let auto_geoip = base_dir
            .as_ref()
            .map(|d| d.join("geoip.db"))
            .filter(|p| p.exists());
        let auto_tz = base_dir
            .as_ref()
            .map(|d| d.join("tz.db"))
            .filter(|p| p.exists());
        let auto_delta = base_dir.map(|d| d.join("osm_delta.db"));

        let mut engine = Self {
            inner,
            overlays: Vec::new(),
            geoip: None,
            timezone: None,
            delta_path: auto_delta,
        };
        if let Some(gp) = auto_geoip {
            let _ = engine.attach_geoip(&gp);
        }
        if let Some(tp) = auto_tz {
            let _ = engine.attach_timezone(&tp);
        }
        for ov in overlay_paths {
            engine.attach_overlay(ov)?;
        }
        Ok(engine)
    }

    /// Attach (or replace) an offline SQLite `tz.db` database for sub-millisecond IANA timezone
    /// lookups and automatic GeoIP timezone enrichment.
    pub fn attach_timezone(&mut self, tz_path: &Path) -> Result<()> {
        let tp_abs = std::fs::canonicalize(tz_path)
            .with_context(|| format!("resolving timezone database {}", tz_path.display()))?;
        let meta = with_cached_timezone(&tp_abs, |reader| Ok(reader.metadata()))?;
        self.timezone = Some(meta);
        Ok(())
    }

    pub fn timezone_metadata(&self) -> Option<&TimezoneMetadata> {
        self.timezone.as_ref()
    }

    /// Resolve `(lat, lon)` offline to its IANA timezone, UTC/DST offsets, and local time.
    pub fn timezone(
        &self,
        lat: f64,
        lon: f64,
        timestamp_opt: Option<i64>,
    ) -> Result<TimezoneResult> {
        let Some(meta) = &self.timezone else {
            anyhow::bail!(
                "no timezone database loaded (place tz.db alongside router.db/core.db or pass --tz)"
            );
        };
        with_cached_timezone(&meta.path, |reader| reader.lookup(lat, lon, timestamp_opt))
    }

    /// Resolve a batch of `(lat, lon, timestamp_opt)` points in parallel using `tz.db`.
    pub fn timezone_batch(
        &self,
        points: &[(f64, f64, Option<i64>)],
    ) -> Result<Vec<Result<TimezoneResult, String>>> {
        if self.timezone.is_none() {
            anyhow::bail!(
                "no timezone database loaded (place tz.db alongside router.db/core.db or pass --tz)"
            );
        }
        Ok(points
            .par_iter()
            .map(|&(lat, lon, ts)| self.timezone(lat, lon, ts).map_err(|e| e.to_string()))
            .collect())
    }

    /// Explicitly point this engine at an `osm_delta.db` live OSM replication file.
    pub fn attach_osm_delta(&mut self, delta_path: &Path) {
        self.delta_path = Some(delta_path.to_path_buf());
    }

    /// Path where this engine expects/watches its live `osm_delta.db` replication file.
    pub fn osm_delta_path(&self) -> Option<&Path> {
        self.delta_path.as_deref()
    }

    /// Live metadata of the active `osm_delta.db` (if present on disk).
    pub fn osm_delta_metadata(&self) -> Option<OsmDeltaMetadata> {
        let p = self.delta_path.as_deref()?;
        if file_fingerprint(p).len == 0 {
            return None;
        }
        OsmDeltaStore::read_metadata(p).ok()
    }

    fn active_delta_path(&self) -> Option<&Path> {
        let p = self.delta_path.as_deref()?;
        (file_fingerprint(p).len > 0).then_some(p)
    }

    /// Attach (or replace) an offline SQLite `geoip.db` database for sub-millisecond IPv4/IPv6
    /// geolocation, ASN lookup, and automatic `focus.ip` search biasing.
    pub fn attach_geoip(&mut self, geoip_path: &Path) -> Result<()> {
        let gp_abs = std::fs::canonicalize(geoip_path)
            .with_context(|| format!("resolving GeoIP database {}", geoip_path.display()))?;
        let meta = with_cached_geoip(&gp_abs, |reader| Ok(reader.metadata()))?;
        self.geoip = Some(meta);
        Ok(())
    }

    pub fn geoip_metadata(&self) -> Option<&GeoIpMetadata> {
        self.geoip.as_ref()
    }

    /// Resolve a single IPv4 or IPv6 address offline using the attached `geoip.db`.
    pub fn geoip(&self, ip: &str) -> Result<GeoIpResult> {
        let Some(meta) = &self.geoip else {
            anyhow::bail!(
                "no GeoIP database loaded (place geoip.db alongside router.db/core.db or pass --geoip)"
            );
        };
        let mut res = with_cached_geoip(&meta.path, |reader| reader.lookup(ip))?;
        // If a public IP block has coordinates without a city/region name, enrich via reverse PIP.
        if res.found && !res.is_private && res.city.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(rev) = self.reverse(
                    lat,
                    lon,
                    &ReverseOptions {
                        limit: 1,
                        max_radius_m: 15_000.0,
                    },
                ) {
                    if let Some(first) = rev.results.first() {
                        if res.city.is_none() {
                            res.city = first
                                .hierarchy
                                .locality
                                .clone()
                                .or_else(|| first.hierarchy.macrohood.clone());
                        }
                        if res.region.is_none() {
                            res.region = first.hierarchy.region.clone();
                        }
                        if res.postcode.is_none() {
                            res.postcode = first.hierarchy.postalcode.clone();
                        }
                        res.label = texspace_index::format_geoip_label(
                            res.city.as_deref(),
                            res.region.as_deref(),
                            res.country_name.as_deref(),
                            res.country_code.as_deref(),
                        );
                    }
                }
            }
        }
        // Automatically enrich missing GeoIP timezone (e.g. DB-IP City Lite) via offline `tz.db`.
        if res.found && !res.is_private && res.timezone.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(tz) = self.timezone(lat, lon, None) {
                    res.timezone = Some(tz.tzid);
                }
            }
        }
        Ok(res)
    }

    /// Resolve a batch of IPv4/IPv6 addresses in parallel using the attached `geoip.db`.
    pub fn geoip_batch(&self, ips: &[String]) -> Result<Vec<Result<GeoIpResult, String>>> {
        if self.geoip.is_none() {
            anyhow::bail!(
                "no GeoIP database loaded (place geoip.db alongside router.db/core.db or pass --geoip)"
            );
        }
        Ok(ips
            .par_iter()
            .map(|ip| self.geoip(ip).map_err(|e| e.to_string()))
            .collect())
    }

    /// Dynamically mount a private overlay SQLite shard on top of the base index without rebuilding.
    pub fn attach_overlay(&mut self, overlay_path: &Path) -> Result<()> {
        let ov_abs =
            std::fs::canonicalize(overlay_path).with_context(|| {
                format!("resolving overlay shard {}", overlay_path.display())
            })?;
        let (entities, attributes) = with_cached_reader(&ov_abs, None, |reader| {
            let meta = reader.read_meta().unwrap_or_default();
            let e = meta
                .get("entities")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let a = meta
                .get("attributes")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            Ok((e, a))
        })?;
        let name = ov_abs
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("overlay")
            .to_string();
        self.overlays.push(OverlayDescriptor {
            name,
            path: ov_abs,
            entities,
            attributes,
        });
        Ok(())
    }

    pub fn overlays(&self) -> &[OverlayDescriptor] {
        &self.overlays
    }

    pub fn shard_descriptors(&self) -> Option<&[ShardDescriptor]> {
        match &self.inner {
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                Some(shards)
            }
            EngineInner::Single { .. } => None,
        }
    }

    /// Return rich engine & shard metadata (used by `GET /v1/meta` and MCP `index_info`).
    pub fn metadata(&self) -> EngineMetadata {
        let (mode, router_schema_version, shards, total_entities, total_attributes, total_parcels) =
            match &self.inner {
                EngineInner::Single {
                    core_path,
                    parcels_path,
                    name,
                    meta_entities,
                    meta_attributes,
                    meta_parcels,
                    bbox,
                } => (
                    "single".to_string(),
                    None,
                    vec![ShardDescriptor {
                        shard_id: 0,
                        name: name.clone(),
                        core_path: core_path.clone(),
                        parcels_path: parcels_path.clone(),
                        min_lat: bbox.0,
                        min_lon: bbox.1,
                        max_lat: bbox.2,
                        max_lon: bbox.3,
                        entities: *meta_entities,
                        attributes: *meta_attributes,
                        parcels: *meta_parcels,
                    }],
                    *meta_entities,
                    *meta_attributes,
                    *meta_parcels,
                ),
                EngineInner::Partitioned {
                    router_schema_version,
                    shards,
                    ..
                } => {
                    let te: i64 = shards.iter().map(|s| s.entities).sum();
                    let ta: i64 = shards.iter().map(|s| s.attributes).sum();
                    let tp: i64 = shards.iter().map(|s| s.parcels).sum();
                    (
                        "partitioned".to_string(),
                        router_schema_version.clone(),
                        shards.clone(),
                        te,
                        ta,
                        tp,
                    )
                }
                EngineInner::MultiPack { shards } => {
                    let te: i64 = shards.iter().map(|s| s.entities).sum();
                    let ta: i64 = shards.iter().map(|s| s.attributes).sum();
                    let tp: i64 = shards.iter().map(|s| s.parcels).sum();
                    ("multi_pack".to_string(), None, shards.clone(), te, ta, tp)
                }
            };
        let ov_entities: i64 = self.overlays.iter().map(|o| o.entities).sum();
        let ov_attrs: i64 = self.overlays.iter().map(|o| o.attributes).sum();
        EngineMetadata {
            engine: "texspace".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            mode,
            router_schema_version,
            total_entities: total_entities + ov_entities,
            total_attributes: total_attributes + ov_attrs,
            total_parcels,
            shards,
            overlays: self.overlays.clone(),
            geoip: self.geoip.clone(),
            timezone: self.timezone.clone(),
            osm_delta: self.osm_delta_metadata(),
            ranking_profiles: vec![
                "balanced".to_string(),
                "delivery".to_string(),
                "real_estate".to_string(),
                "consumer".to_string(),
                "emergency".to_string(),
            ],
        }
    }

    pub fn query(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        // Fast-path direct WGS84 coordinates (`"37.7749, -122.4194"`) & Plus Codes (`"8Q7XMQJ9+X7"`)
        // across all partitioned shards & overlays via direct reverse enrichment (`< 1 ms`).
        if let Some((lat, lon, kind)) = parse_direct_coordinate(text) {
            let t0 = Instant::now();
            let rev = self
                .reverse(
                    lat,
                    lon,
                    &ReverseOptions {
                        limit: 1,
                        max_radius_m: 500.0,
                    },
                )
                .ok();
            let top_rev = rev.and_then(|r| r.results.into_iter().next());
            let (label, apn, parcel_geometry) = match top_rev {
                Some(r) => (
                    format!("{} ({lat:.5}, {lon:.5})", r.label),
                    r.apn,
                    r.parcel_geometry,
                ),
                None => (format!("{lat:.6}, {lon:.6}"), None, None),
            };
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Ok(SearchResponse {
                query: text.to_string(),
                results: vec![SearchResult {
                    entity_id: 0,
                    source: Source::Osm,
                    layer: Layer::Address,
                    source_id: format!("{kind}:{lat:.6}:{lon:.6}"),
                    name: text.trim().to_string(),
                    label,
                    lat,
                    lon,
                    score: 10.5,
                    confidence: 0.99,
                    match_type: kind.to_string(),
                    match_level: kind.to_string(),
                    housenumber: None,
                    unit: None,
                    apn,
                    parcel_geometry,
                    matched_attributes: vec![text.trim().to_string()],
                    matched_tokens: vec![text.trim().to_string()],
                    unmatched_tokens: Vec::new(),
                    conflicting_tokens: Vec::new(),
                    rank_features: None,
                }],
                timings: QueryTimingsMs {
                    subsequence_ms: 0.0,
                    texspace_dfs_ms: 0.0,
                    resolve_rank_ms: ms,
                    total_ms: ms,
                },
                explain: None,
            });
        }

        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                name,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                let mut resp = execute_query(reader, text, opts)?;
                if let Some(exp) = &mut resp.explain {
                    exp.routed_shards = vec![name.clone()];
                }
                Ok(resp)
            })?,
            EngineInner::Partitioned {
                router_path,
                shards,
                ..
            } => execute_partitioned_query(router_path, shards, text, opts)?,
            EngineInner::MultiPack { shards } => execute_multipack_query(shards, text, opts)?,
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };

        // Suppress any deleted OSM source_ids from immutable base shards via cached tombstones.
        let mut merged = std::mem::take(&mut base.results);
        if let Some(dp) = active_delta {
            with_cached_tombstones(dp, |tombs| {
                if !tombs.is_empty() {
                    merged.retain(|r| !tombs.contains(&r.source_id));
                }
            });
            if let Ok(sr) = with_cached_reader(dp, None, |reader| execute_query(reader, text, opts)) {
                if let Some(exp) = &mut base.explain {
                    exp.routed_shards.push("osm_delta".to_string());
                    if let Some(dexp) = sr.explain {
                        exp.states_explored += dexp.states_explored;
                        exp.raw_interpretations += dexp.raw_interpretations;
                        exp.amrs.extend(dexp.amrs);
                    }
                }
                for mut hit in sr.results {
                    // Fresh live OSM diff tiebreak (+0.20) so modified/created records override
                    // older base-shard snapshots without beating stronger base matches.
                    hit.score += 0.20;
                    merged.push(hit);
                }
            }
        }

        if !self.overlays.is_empty() {
            let ov_responses: Vec<Result<(String, SearchResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_query(reader, text, opts)?))
                    })
                })
                .collect();

            for res in ov_responses {
                let (ov_name, sr) = res?;
                if let Some(exp) = &mut base.explain {
                    exp.routed_shards.push(format!("overlay:{ov_name}"));
                    if let Some(oexp) = sr.explain {
                        exp.states_explored += oexp.states_explored;
                        exp.raw_interpretations += oexp.raw_interpretations;
                        exp.amrs.extend(oexp.amrs);
                    }
                }
                for mut hit in sr.results {
                    // Slight tiebreak (+0.15) so caller's private overlay record overrides generic
                    // public duplicates at identical coordinates without distorting unrelated matches.
                    hit.score += 0.15;
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    merged.push(hit);
                }
            }
        }
        base.results = merge_and_dedupe_results(merged, limit);
        base.timings.total_ms += t_ov.elapsed().as_secs_f64() * 1000.0;
        Ok(base)
    }

    /// Sub-millisecond reverse geocoding (`(lat, lon)` -> Parcel PIP -> Address -> POI/Street -> WOF Hierarchy).
    pub fn reverse(&self, lat: f64, lon: f64, opts: &ReverseOptions) -> Result<ReverseResponse> {
        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                name,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                let mut resp = execute_reverse(reader, lat, lon, opts)?;
                resp.routed_shards = vec![name.clone()];
                Ok(resp)
            })?,
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                execute_partitioned_reverse(shards, lat, lon, opts)?
            }
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };

        if let Some(dp) = active_delta {
            with_cached_tombstones(dp, |tombs| {
                if !tombs.is_empty() {
                    base.results.retain(|r| !tombs.contains(&r.source_id));
                }
            });
            if let Ok(resp) =
                with_cached_reader(dp, None, |reader| execute_reverse(reader, lat, lon, opts))
            {
                base.routed_shards.push("osm_delta".to_string());
                base.results.extend(resp.results);
            }
        }

        if !self.overlays.is_empty() {
            let ov_res: Vec<Result<(String, ReverseResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_reverse(reader, lat, lon, opts)?))
                    })
                })
                .collect();

            for r in ov_res {
                let (ov_name, resp) = r?;
                base.routed_shards.push(format!("overlay:{ov_name}"));
                for mut hit in resp.results {
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    base.results.push(hit);
                }
            }
        }
        base.results.sort_unstable_by(|a, b| {
            a.distance_m
                .total_cmp(&b.distance_m)
                .then_with(|| b.confidence.total_cmp(&a.confidence))
        });
        base.results.truncate(limit);
        base.total_ms += t_ov.elapsed().as_secs_f64() * 1000.0;
        Ok(base)
    }

    /// Sub-3ms typeahead / autocomplete with S2 viewport & focus bias across partitioned shards & overlays.
    pub fn autocomplete(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                execute_autocomplete(reader, text, opts)
            })?,
            EngineInner::Partitioned {
                router_path,
                shards,
                ..
            } => execute_partitioned_autocomplete(router_path, shards, text, opts)?,
            EngineInner::MultiPack { shards } => {
                execute_multipack_autocomplete(shards, text, opts)?
            }
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let mut merged = std::mem::take(&mut base.results);
        if let Some(dp) = active_delta {
            with_cached_tombstones(dp, |tombs| {
                if !tombs.is_empty() {
                    merged.retain(|r| !tombs.contains(&r.source_id));
                }
            });
            if let Ok(resp) =
                with_cached_reader(dp, None, |reader| execute_autocomplete(reader, text, opts))
            {
                for mut hit in resp.results {
                    hit.score += 0.20;
                    merged.push(hit);
                }
            }
        }

        if !self.overlays.is_empty() {
            let ov_res: Vec<Result<(String, SearchResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_autocomplete(reader, text, opts)?))
                    })
                })
                .collect();

            for r in ov_res {
                let (ov_name, resp) = r?;
                for mut hit in resp.results {
                    hit.score += 0.15;
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    merged.push(hit);
                }
            }
        }
        base.results = merge_and_dedupe_autocomplete(merged, limit);
        Ok(base)
    }

    /// Field-level structured geocoding with field-concordance scoring and messy-field recovery.
    pub fn structured(&self, req: &crate::StructuredQuery) -> Result<crate::StructuredResponse> {
        crate::execute_structured(self, req)
    }

    /// Relational spatial proximity & directional search (Paper Section 7).
    pub fn nearby(&self, req: &crate::NearbyQuery) -> Result<crate::NearbyResponse> {
        crate::execute_nearby(self, req)
    }

    /// Parse & execute a natural-language relational query such as `"hospitals within 2km of SFO"`
    /// or `"200m north of Market and Castro, San Francisco"`.
    pub fn nearby_text(&self, text: &str, limit: usize) -> Result<Option<crate::NearbyResponse>> {
        let Some(mut parsed) = crate::parse_relational_query(text) else {
            return Ok(None);
        };
        if limit > 0 {
            parsed.limit = limit;
        }
        Ok(Some(crate::execute_nearby(self, &parsed)?))
    }

    /// Visit each shard & overlay reader whose bounding box intersects the target `(min_lat, min_lon, max_lat, max_lon)`.
    /// Used by the relational spatial query engine (`nearby`).
    pub(crate) fn collect_from_bbox_readers<T: Send>(
        &self,
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        f: impl Fn(&IndexReader, Option<&str>) -> Result<Vec<T>> + Sync,
    ) -> Result<Vec<T>> {
        let mut targets: Vec<(PathBuf, Option<PathBuf>, Option<String>)> = Vec::new();
        match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                ..
            } => {
                targets.push((core_path.clone(), parcels_path.clone(), None));
            }
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                for sd in shards {
                    if sd.max_lat >= min_lat - 0.1
                        && sd.min_lat <= max_lat + 0.1
                        && sd.max_lon >= min_lon - 0.1
                        && sd.min_lon <= max_lon + 0.1
                    {
                        targets.push((sd.core_path.clone(), sd.parcels_path.clone(), None));
                    }
                }
            }
        }
        for ov in &self.overlays {
            targets.push((ov.path.clone(), None, Some(ov.name.clone())));
        }

        let chunks: Vec<Result<Vec<T>>> = targets
            .par_iter()
            .map(|(core, parcels, ov_name)| {
                with_cached_reader(core, parcels.as_deref(), |reader| {
                    f(reader, ov_name.as_deref())
                })
            })
            .collect();

        let mut out = Vec::new();
        for c in chunks {
            out.extend(c?);
        }
        Ok(out)
    }
}

fn execute_partitioned_query(
    router_path: &Path,
    shards: &[ShardDescriptor],
    query: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t_total = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    let tokens = tokenize(query);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: query.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let selected_indices = with_cached_router(router_path, |router| {
        route_shards(router, shards, query, &tokens, opts)
    })?;
    let selected_names: Vec<String> = selected_indices
        .iter()
        .map(|&i| shards[i].name.clone())
        .collect();

    // Execute query in parallel across routed shards (fast-path single shard avoids rayon dispatch overhead).
    // Always fetch at least 8 candidates per shard BEFORE cross-shard / intra-shard geographic
    // grounding guards run so `limit=1` is strictly consistent with `limit=5` (prevents a dropped-city
    // address from hiding the true city/postcode fallback when `limit=1`!).
    let mut shard_opts = opts.clone();
    shard_opts.limit = opts.limit.max(8);
    let compact_budget = shards.len() > 8;
    let shard_responses: Vec<Result<SearchResponse>> = if selected_indices.len() == 1 {
        let sd = &shards[selected_indices[0]];
        vec![with_cached_reader_budget(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            compact_budget,
            |reader| execute_query(reader, query, &shard_opts),
        )]
    } else {
        selected_indices
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_query(reader, query, &shard_opts),
                )
            })
            .collect()
    };

    let mut all_results: Vec<SearchResult> = Vec::new();
    let mut max_subseq_ms = 0.0f64;
    let mut max_dfs_ms = 0.0f64;
    let mut max_resolve_ms = 0.0f64;
    let mut merged_explain: Option<ExplainTrace> = None;

    for res in shard_responses {
        let sr = res?;
        max_subseq_ms = max_subseq_ms.max(sr.timings.subsequence_ms);
        max_dfs_ms = max_dfs_ms.max(sr.timings.texspace_dfs_ms);
        max_resolve_ms = max_resolve_ms.max(sr.timings.resolve_rank_ms);
        all_results.extend(sr.results);
        if let Some(exp) = sr.explain {
            match &mut merged_explain {
                None => merged_explain = Some(exp),
                Some(acc) => {
                    acc.states_explored += exp.states_explored;
                    acc.raw_interpretations += exp.raw_interpretations;
                    acc.amrs.extend(exp.amrs);
                }
            }
        }
    }

    let deduped = merge_and_dedupe_results(all_results, limit);

    if let Some(exp) = &mut merged_explain {
        exp.routed_shards = selected_names;
    }

    Ok(SearchResponse {
        query: query.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: max_subseq_ms,
            texspace_dfs_ms: max_dfs_ms,
            resolve_rank_ms: max_resolve_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        explain: merged_explain,
    })
}

fn merge_and_dedupe_results(mut all_results: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    // Cross-shard geographic-grounding & spatial-join guard:
    // 1. If any routed shard explained a query with >= 2 geographic attributes (e.g. `gb_lon` matching
    //    `["baker st", "london"]`) covering a non-numeric geographic token (`"london"`), penalize
    //    ungrounded single-attribute street interpolations from other shards that dropped it.
    // 2. If any routed shard resolved a true multi-attribute spatial join (`matched_attributes.len() >= 2`,
    //    e.g. `in_north` matching `["taj mahal", "agra"]`) covering the exact same token count, penalize
    //    a noisy single-attribute Overture commercial POI from another shard (e.g. a restaurant in
    //    South India literally named `"Taj Mahal, Agra."`) so genuine spatial joins always win!
    let mut grounded_word_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_admin_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_local_admin_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut grounded_postal_tokens: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
    let mut max_spatial_join_tokens: usize = 0;
    for r in &all_results {
        if r.matched_attributes.len() >= 2 {
            max_spatial_join_tokens = max_spatial_join_tokens.max(r.matched_tokens.len());
            for t in &r.matched_tokens {
                if t.chars().count() >= 3 && !t.bytes().any(|b| b.is_ascii_digit()) {
                    grounded_word_tokens
                        .entry(t.clone())
                        .or_default()
                        .push((r.lat, r.lon));
                }
            }
            // Also ground exact local admin & postal attributes discovered inside multi-attribute
            // spatial joins on fine layers (e.g. `gb_sct` matching `["cavendish way", "glenrothes", "gb"]`
            // as `Layer::Street`, or `it_it` matching `["via xxiv maggio", "fidenza", "43036"]`),
            // so remote shards dropping `"glenrothes"` / `"gosport"` / `"43036"` get penalized!
            if r.confidence >= 0.25
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::Venue
                        | texspace_ingest::Layer::Landmark
                        | texspace_ingest::Layer::Campus
                )
            {
                let primary_norm = normalize_attribute(&r.name);
                for attr in &r.matched_attributes {
                    if is_broad_country_or_code_attr(attr)
                        || *attr == primary_norm
                        || crate::resolve::attr_has_street_suffix(attr)
                    {
                        continue;
                    }
                    let compact_attr: String =
                        attr.chars().filter(|c| !c.is_whitespace()).collect();
                    let attr_is_postal =
                        texspace_text::is_international_postal_token(&compact_attr);
                    for tok in attr.split_whitespace() {
                        let is_postal_tok = ((4..=5).contains(&tok.len())
                            && tok.bytes().all(|b| b.is_ascii_digit()))
                            || texspace_text::is_international_postal_token(tok)
                            || (attr_is_postal && tok.bytes().any(|b| b.is_ascii_digit()));
                        let is_place_tok = tok.chars().count() >= 4
                            && !tok.bytes().any(|b| b.is_ascii_digit())
                            && !is_broad_country_token(tok);
                        if is_postal_tok || is_place_tok {
                            grounded_admin_tokens
                                .entry(tok.to_string())
                                .or_default()
                                .push((r.lat, r.lon));
                            grounded_local_admin_tokens
                                .entry(tok.to_string())
                                .or_default()
                                .push((r.lat, r.lon));
                            if is_postal_tok {
                                grounded_postal_tokens
                                    .entry(tok.to_string())
                                    .or_default()
                                    .push((r.lat, r.lon));
                            }
                        }
                    }
                }
            }
        }
        if matches!(
            r.layer,
            texspace_ingest::Layer::Locality
                | texspace_ingest::Layer::Macrohood
                | texspace_ingest::Layer::PostalCode
                | texspace_ingest::Layer::Region
                | texspace_ingest::Layer::Country
        ) && r.confidence >= 0.25
        {
            let is_local_admin = matches!(
                r.layer,
                texspace_ingest::Layer::Locality
                    | texspace_ingest::Layer::Macrohood
                    | texspace_ingest::Layer::PostalCode
            );
            let is_postal_layer = r.layer == texspace_ingest::Layer::PostalCode;
            for t in &r.matched_tokens {
                // Only ground tokens that matched an exact attribute token (never fuzzy village
                // typos like `"Longdon"` fuzzy-matching `"london"`!).
                let is_exact_attr_tok = r
                    .matched_attributes
                    .iter()
                    .any(|a| a.split_whitespace().any(|w| w == t));
                if !is_exact_attr_tok {
                    continue;
                }
                let is_postal_tok = (t.len() == 5 && t.bytes().all(|b| b.is_ascii_digit()))
                    || texspace_text::is_international_postal_token(t)
                    || (is_postal_layer && t.bytes().any(|b| b.is_ascii_digit()));
                if (t.chars().count() >= 4 && !t.bytes().any(|b| b.is_ascii_digit()))
                    || is_postal_tok
                {
                    grounded_admin_tokens
                        .entry(t.clone())
                        .or_default()
                        .push((r.lat, r.lon));
                    if is_local_admin && !is_broad_country_token(t) {
                        grounded_local_admin_tokens
                            .entry(t.clone())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                    if is_postal_tok {
                        grounded_postal_tokens
                            .entry(t.clone())
                            .or_default()
                            .push((r.lat, r.lon));
                    }
                }
            }
        }
    }
    let is_spatially_far_drop =
        |r_lat: f64, r_lon: f64, tok: &str, map: &HashMap<String, Vec<(f64, f64)>>| -> bool {
            match map.get(tok) {
                None => false,
                Some(coords) => coords
                    .iter()
                    .all(|&(la, lo)| haversine_meters(r_lat, r_lon, la, lo) > 35_000.0),
            }
        };
    if !grounded_word_tokens.is_empty()
        || !grounded_admin_tokens.is_empty()
        || !grounded_local_admin_tokens.is_empty()
    {
        for r in &mut all_results {
            // Count UNIQUE matched attributes narrower than a bare country name or 2-letter code
            // (prevents duplicate repeated query tokens like `"LISBOA Lisboa"` -> `["lisbon", "lisbon"]`
            // or `"Москва ... Москва"` -> `["moskva", "moskva"]` from double-counting as 2 distinct attrs!).
            let unique_specific_attrs: std::collections::HashSet<&str> = r
                .matched_attributes
                .iter()
                .map(String::as_str)
                .filter(|a| !is_broad_country_or_code_attr(a))
                .collect();
            let specific_attr_cnt = unique_specific_attrs.len();
            // Detect single-attribute fuzzy hijacking of an exact grounded city/locality on another
            // continent (e.g. `"LISBOA Lisboa pt"` fuzzy-matching street `"7 Lisbon"` in the Philippines
            // 12,156 km away from exact `Locality("Lisboa")`).
            if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Venue
                )
            {
                let fuzzy_hijacked_local = r.matched_tokens.iter().any(|t| {
                    let matched_exact = r
                        .matched_attributes
                        .iter()
                        .any(|a| a.split_whitespace().any(|w| w == t));
                    !matched_exact
                        && is_spatially_far_drop(r.lat, r.lon, t, &grounded_local_admin_tokens)
                });
                if fuzzy_hijacked_local {
                    r.score -= 4.5;
                }
            }
            if r.matched_attributes.len() <= 1 && r.match_type == "interpolated" {
                let dropped_grounded = r.unmatched_tokens.iter().any(|u| {
                    is_spatially_far_drop(r.lat, r.lon, u, &grounded_word_tokens)
                        || is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens)
                });
                if dropped_grounded {
                    r.score -= 3.2;
                }
            } else if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Address
                        | texspace_ingest::Layer::Parcel
                        | texspace_ingest::Layer::PostalCode
                )
            {
                let dropped_admin_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens)
                            || is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                if dropped_admin_cnt > 0 {
                    // Penalize an ungrounded Address/Parcel/PostalCode (> 35 km from any grounded
                    // match for the dropped city/postcode/country) so rural addresses 10 km outside
                    // an unincorporated town stay untouched while remote wrong-region hits lose.
                    r.score -= (2.8 + 1.4 * (dropped_admin_cnt as f64)).min(6.0);
                }
            } else if specific_attr_cnt <= 1
                && matches!(
                    r.layer,
                    texspace_ingest::Layer::Venue
                        | texspace_ingest::Layer::Landmark
                        | texspace_ingest::Layer::Campus
                        | texspace_ingest::Layer::Street
                        | texspace_ingest::Layer::Locality
                        | texspace_ingest::Layer::Macrohood
                        | texspace_ingest::Layer::Region
                )
            {
                let dropped_local_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                let dropped_admin = r
                    .unmatched_tokens
                    .iter()
                    .any(|u| is_spatially_far_drop(r.lat, r.lon, u, &grounded_admin_tokens));
                if dropped_local_cnt > 0 {
                    // Penalize a remote POI/Street/Locality (> 35 km from the grounded city/borough/postcode,
                    // e.g. `"Saint Pauls"` NC vs `"Sheffield S1 2JL"` UK, or `"Port Elizabeth"` St Vincent
                    // vs `"6045 South Africa"`, or `"Aquila"` vs `"Oristano 09170"`).
                    r.score -= (3.6 + 1.4 * (dropped_local_cnt as f64)).min(6.5);
                } else if dropped_admin {
                    r.score -= 2.4;
                } else if r.source == texspace_ingest::Source::Overture
                    && max_spatial_join_tokens >= r.matched_tokens.len()
                    && max_spatial_join_tokens >= 2
                {
                    r.score -= 1.2;
                }
            } else if matches!(
                r.layer,
                texspace_ingest::Layer::Address
                    | texspace_ingest::Layer::Parcel
                    | texspace_ingest::Layer::Street
                    | texspace_ingest::Layer::Venue
                    | texspace_ingest::Layer::Landmark
                    | texspace_ingest::Layer::Campus
            ) {
                // Multi-attribute remote hit that matched a broad Region + Street (e.g.
                // `["via 24 maggio", "emilia romagna"]` in Molinella 131 km away) while dropping
                // >= 2 spatially-far local admin tokens (city + postcode) or dropping a spatially-far
                // postal code without matching any postal code itself.
                let dropped_local_cnt = r
                    .unmatched_tokens
                    .iter()
                    .filter(|u| {
                        is_spatially_far_drop(r.lat, r.lon, u, &grounded_local_admin_tokens)
                    })
                    .count();
                let dropped_far_postal = r
                    .unmatched_tokens
                    .iter()
                    .any(|u| is_spatially_far_drop(r.lat, r.lon, u, &grounded_postal_tokens));
                let r_has_postal_attr = r.matched_attributes.iter().any(|a| {
                    let compact: String = a.chars().filter(|c| !c.is_whitespace()).collect();
                    texspace_text::is_international_postal_token(&compact)
                        || (compact.len() == 4 && compact.bytes().all(|b| b.is_ascii_digit()))
                });
                if dropped_local_cnt >= 2 || (dropped_far_postal && !r_has_postal_attr) {
                    r.score -= (3.2 + 0.8 * (dropped_local_cnt as f64)).min(5.5);
                }
            }
        }
    }

    all_results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(limit);
    let mut deduped_norms: Vec<String> = Vec::with_capacity(limit);
    for cand in all_results {
        let cand_norm = normalize_attribute(&cand.name);
        let cand_is_addr = matches!(cand.layer, Layer::Parcel | Layer::Address);
        let cand_is_poi = matches!(cand.layer, Layer::Landmark | Layer::Venue | Layer::Campus);

        let mut merged_into_existing = false;
        for (existing, ex_norm) in deduped.iter_mut().zip(deduped_norms.iter()) {
            let same_source_id = existing.source_id == cand.source_id;
            let ex_is_addr = matches!(existing.layer, Layer::Parcel | Layer::Address);
            let ex_is_poi = matches!(existing.layer, Layer::Landmark | Layer::Venue | Layer::Campus);
            let same_name = !cand_norm.is_empty() && *ex_norm == cand_norm;
            let dist_m = haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon);

            let same_addr = same_name && cand_is_addr && ex_is_addr && dist_m < 250.0;
            let same_ent = same_name
                && ((existing.layer == cand.layer) || (cand_is_poi && ex_is_poi))
                && dist_m < 150.0;

            if same_source_id || same_addr || same_ent {
                // Multi-source conflation: promote an address hit to Tier-1 official cadastral
                // parcel polygon/centroid/APN when a Parcel shard resolves the same address within 250m.
                if same_addr && existing.layer == Layer::Address && cand.layer == Layer::Parcel {
                    existing.entity_id = cand.entity_id;
                    existing.source = cand.source;
                    existing.layer = Layer::Parcel;
                    existing.source_id = cand.source_id.clone();
                    existing.lat = cand.lat;
                    existing.lon = cand.lon;
                    existing.match_type = cand.match_type.clone();
                    existing.match_level = cand.match_level.clone();
                    existing.apn = cand.apn.clone();
                    existing.parcel_geometry = cand.parcel_geometry.clone();
                    existing.score = existing.score.max(cand.score);
                    existing.confidence = existing.confidence.max(cand.confidence);
                } else if same_ent
                    && existing.source == Source::Overture
                    && matches!(cand.source, Source::Osm | Source::Geonames)
                    && cand.score + 0.35 >= existing.score
                {
                    existing.entity_id = cand.entity_id;
                    existing.source = cand.source;
                    existing.source_id = cand.source_id.clone();
                    existing.lat = cand.lat;
                    existing.lon = cand.lon;
                    existing.score = existing.score.max(cand.score);
                    existing.confidence = existing.confidence.max(cand.confidence);
                }
                merged_into_existing = true;
                break;
            }
        }
        if !merged_into_existing {
            deduped.push(cand);
            deduped_norms.push(cand_norm);
            // Allow scanning slightly past `limit` so a slightly lower-scored Parcel shard can
            // still conflate into an existing top-`limit` Address hit before final truncation.
            if deduped.len() >= limit.saturating_mul(2).max(10) {
                break;
            }
        }
    }
    deduped.truncate(limit);
    deduped
}

fn is_broad_country_token(tok: &str) -> bool {
    matches!(
        tok,
        "france"
            | "germany"
            | "deutschland"
            | "spain"
            | "espana"
            | "italy"
            | "italia"
            | "netherlands"
            | "nederland"
            | "canada"
            | "australia"
            | "brazil"
            | "brasil"
            | "mexico"
            | "japan"
            | "china"
            | "taiwan"
            | "india"
            | "poland"
            | "polska"
            | "switzerland"
            | "austria"
            | "belgium"
            | "sweden"
            | "norway"
            | "denmark"
            | "finland"
            | "portugal"
            | "ireland"
            | "england"
            | "scotland"
            | "wales"
            | "united"
            | "states"
            | "kingdom"
            | "america"
    )
}

fn is_broad_country_or_code_attr(attr: &str) -> bool {
    (attr.len() == 2 && attr.bytes().all(|b| b.is_ascii_alphabetic()))
        || matches!(
            attr,
            "usa" | "united states" | "united kingdom" | "great britain" | "new zealand"
        )
        || is_broad_country_token(attr)
}

fn merge_and_dedupe_autocomplete(
    mut all: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    all.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|existing: &SearchResult| {
            existing.source_id == cand.source_id
                || (existing.label.eq_ignore_ascii_case(&cand.label)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 200.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}

/// Select 1..=N candidate shards using `router.db`'s `RoaringBitmap` attribute & APN shard maps.
/// Scales transparently to 1,000+ shards globally while guaranteeing zero false drops on
/// conflicting cross-shard terms or all-typo queries.
fn route_shards(
    router: &RouterReader,
    shards: &[ShardDescriptor],
    raw_query: &str,
    tokens: &[String],
    opts: &QueryOptions,
) -> Result<Vec<usize>> {
    let n = shards.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }

    // 1. Apply hard boundary_rect filter if caller specified a bounding box.
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    // 2. Direct APN/TMK mask lookup (highest priority).
    let apn_cands = extract_apn_candidates(raw_query);
    let mut apn_union = RoaringBitmap::new();
    if !apn_cands.is_empty() {
        let apn_maps = router.lookup_apn_shards(&apn_cands)?;
        for bm in apn_maps.values() {
            apn_union |= bm & &allowed;
        }
    }

    // 3. Attribute subsequence shard lookup (including compound split/merge variants),
    //    excluding extracted sub-premise / PO Box tokens (`Apt 4B`, `Suite 300`, `PO Box 1234`),
    //    and bridging mid-query parentheticals (`Hammersmith (H&C Line) Underground Station`).
    let unit_skip_mask = extract_sub_premise(raw_query, tokens)
        .map(|u| u.token_mask)
        .unwrap_or(0);
    let paren_mask = crate::subsequence::compute_mid_paren_mask(raw_query, tokens);
    let subseqs = crate::subsequence::enumerate_subsequences_with_paren(
        tokens,
        opts.search_config.max_subseq_tokens,
        unit_skip_mask,
        paren_mask,
    );
    let compounds: Vec<Vec<String>> = subseqs
        .iter()
        .map(crate::subsequence::generate_compound_variants)
        .collect();
    let mut unique_texts: Vec<String> = Vec::with_capacity(subseqs.len() * 2);
    for (s, cands) in subseqs.iter().zip(compounds.iter()) {
        unique_texts.push(s.text.clone());
        unique_texts.extend(cands.iter().cloned());
    }
    unique_texts.sort();
    unique_texts.dedup();
    let attr_entries = router.lookup_attr_entries(&unique_texts)?;

    let mut shard_token_cov = vec![0u64; n];
    let mut shard_selective_score = vec![0.0f64; n];
    let mut exact_covered_any_shard = 0u64;

    // First identify tokens covered by a 2-token street-suffix phrase (e.g. `"baker st"`),
    // so an incidental single-token town name (`"baker"`, CA/TX) does not double-count against
    // the real target shard (`gb_lon` for `"221B Baker Street, London"`), while NEVER down-weighting
    // real city names (`"berlin"`, `"agra"`) that also appear inside a noisy 3-token POI name!
    let mut street_phrase_mask = 0u64;
    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        if sub.len != 2 {
            continue;
        }
        let ends_street = sub
            .text
            .split_whitespace()
            .last()
            .is_some_and(texspace_text::is_bare_street_affix);
        if !ends_street {
            continue;
        }
        let matched_entry = attr_entries
            .get(&sub.text)
            .or_else(|| cands.iter().find_map(|c| attr_entries.get(c)));
        if let Some(entry) = matched_entry {
            if !(&entry.shards & &allowed).is_empty() {
                street_phrase_mask |= sub.mask;
            }
        }
    }

    let mut prominent_admin_shards: Vec<usize> = Vec::new();
    let mut shard_has_postal = vec![false; n];
    let has_following_street_affix = tokens
        .iter()
        .skip(1)
        .take(4)
        .any(|t| texspace_text::is_bare_street_affix(t));
    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        // Ignore bare 1–3 digit house numbers (e.g. `"400"`, `"43"`, `"1"`, `"99"`) AND leading
        // 4-digit street house numbers right before a street phrase (`"2750 middlefield rd"` — so `"4101"`
        // isn't hijacked by South Brisbane's Australian postcode!), while PRESERVING real 4-digit
        // postcodes (AU/CH/BE/AT/DK/NO: `"2750 penrith"`, `"8001 zurich"`, `"2160 merrylands"`).
        if sub.len == 1
            && sub.text.bytes().all(|b| b.is_ascii_digit())
            && (sub.text.len() <= 3
                || (sub.text.len() == 4
                    && sub.start == 0
                    && (has_following_street_affix || (street_phrase_mask & 0b110) != 0)))
        {
            continue;
        }
        let is_postal_sub = (sub.len == 1
            && (texspace_text::is_international_postal_token(&sub.text)
                || (sub.text.len() == 4
                    && sub.text.bytes().all(|b| b.is_ascii_digit())
                    && sub.start > 0)))
            || (sub.len == 2
                && sub.text.len() >= 6
                && sub
                    .text
                    .split_whitespace()
                    .all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric()))
                && sub.text.bytes().any(|b| b.is_ascii_digit())
                && texspace_text::is_international_postal_token(
                    &sub.text.replace(' ', ""),
                ));
        let matched_entry = attr_entries
            .get(&sub.text)
            .or_else(|| cands.iter().find_map(|c| attr_entries.get(c)));
        if let Some(entry) = matched_entry {
            let masked = &entry.shards & &allowed;
            let shard_cnt = masked.len();
            if shard_cnt == 0 {
                continue;
            }
            exact_covered_any_shard |= sub.mask;
            // Down-weight single-token sub-spans completely contained inside a matched street phrase.
            let subspan_factor = if sub.len == 1 && (sub.mask & street_phrase_mask) == sub.mask {
                0.15
            } else {
                1.0
            };
            // Cap single-subsequence selectivity weight at 2.0 so a noisy 3-token POI containing a
            // city name on the wrong continent (`"Taj Mahal, Agra."` in South India) cannot drown out
            // the actual city + landmark shard (`in_north`).
            // Give postal codes a strong floor so a real ZIP/PLZ/postcode (even if shared with 4-5
            // other countries globally) keeps the true postcode shard competitive against a conflicting city!
            let base_w = (sub.len as f64).min(2.0) / (shard_cnt as f64);
            let weight = if is_postal_sub {
                base_w.max(0.55) * subspan_factor
            } else {
                base_w * subspan_factor
            };
            for sid in masked.iter() {
                let i = sid as usize;
                if i < n {
                    shard_token_cov[i] |= sub.mask;
                    shard_selective_score[i] += weight;
                    if is_postal_sub {
                        shard_has_postal[i] = true;
                    }
                }
            }
            // Router v3 prominence tiebreak: ONLY apply when `top_shards` genuinely differentiates
            // prominence (NOT on uniform country-wide ties like `"united states"` tied at `252` across
            // all 52 US states, which would otherwise arbitrarily favor `us_ak`/`us_al`/`us_ar`/`us_az`!).
            let has_prominence_contrast = !entry.top_shards.is_empty()
                && (shard_cnt <= 6
                    || entry.top_shards[0].1
                        > entry.top_shards.last().map(|t| t.1).unwrap_or(0).saturating_add(6));
            if shard_cnt > 1 && has_prominence_contrast {
                for &(sid, pop_u8) in &entry.top_shards {
                    let i = sid as usize;
                    if i < n && allowed.contains(sid) {
                        let p = pop_u8 as f64 / 255.0;
                        shard_selective_score[i] += p * p * 1.80 * subspan_factor;
                    }
                }
                if subspan_factor >= 0.5 {
                    if let Some(&(top_sid, top_pop)) = entry.top_shards.first() {
                        let ti = top_sid as usize;
                        if top_pop >= 150 && ti < n && allowed.contains(top_sid) {
                            prominent_admin_shards.push(ti);
                        }
                    }
                }
            }
        }
    }

    // Co-occurrence boost: a shard matching BOTH a postal code AND at least one other query
    // token (e.g. `us_ny` matching `"heron rd"` + `"13646"` in `"13 Heron Road 13646 Phoenix"`)
    // gets a decisive boost so postal-vs-city conflicts always route to the true postcode shard!
    for i in 0..n {
        if shard_has_postal[i] && shard_token_cov[i].count_ones() >= 2 {
            shard_selective_score[i] += 1.25;
        }
    }

    // Capture exact-only scores BEFORE fuzzy admin assist so repeated uncovered county/noise words
    // (e.g. `"Broward, Plantation Broward US"` fuzzy-matching `"Browary"` Ukraine twice!) can never
    // evict the highest-exact-coverage shard (`us_fl`).
    let exact_selective_score = shard_selective_score.clone();

    // Router v3 global fuzzy admin fallback/assist:
    // If all tokens missed exact lookup (`"Tokio"`, `"Londn"`), OR when operating at multi-region
    // scale (> 4 shards) and uncovered non-numeric tokens remain (`"10 Downing St Londn"`),
    // consult the embedded global admin trigram index (`< 0.5 ms`) to pinpoint misspelled cities/regions!
    let has_uncovered_word = tokens.iter().enumerate().any(|(idx, tok)| {
        idx < 64
            && (exact_covered_any_shard & (1u64 << idx)) == 0
            && tok.chars().count() >= 4
            && !tok.chars().all(|c| c.is_ascii_digit())
    });
    if exact_covered_any_shard == 0 || (n > 4 && has_uncovered_word) {
        let mut uncovered_toks: Vec<String> = if exact_covered_any_shard == 0 {
            tokens.to_vec()
        } else {
            tokens
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx < 64 && (exact_covered_any_shard & (1u64 << *idx)) == 0)
                .map(|(_, t)| t.clone())
                .collect()
        };
        uncovered_toks.sort();
        uncovered_toks.dedup();
        let fuzzy_scale = if exact_covered_any_shard == 0 { 1.0 } else { 0.35 };
        if let Ok(fuzzy_hits) = router.fuzzy_lookup_admin_shards(&uncovered_toks, &allowed, 6) {
            for (sid, fscore) in fuzzy_hits {
                let i = sid as usize;
                if i < n {
                    shard_selective_score[i] += fscore * fuzzy_scale;
                }
            }
        }
    }

    // Precompute shard distance to `focus_point` (when provided) for proximity routing & tie-breaking.
    let shard_dist_m: Option<Vec<f64>> = opts.focus_point.map(|(fla, flo)| {
        shards
            .iter()
            .map(|sd| dist_to_bbox(fla, flo, sd))
            .collect()
    });
    let max_exact_cov: u32 = if exact_covered_any_shard != 0 {
        allowed
            .iter()
            .filter_map(|sid| {
                let i = sid as usize;
                (i < n).then(|| shard_token_cov[i].count_ones())
            })
            .max()
            .unwrap_or(0)
    } else {
        0
    };

    // Identify the highest-exact-coverage shard (breaking ties by exact selective score, then
    // proximity to `focus_point` if provided) when exact attributes matched so fuzzy assist
    // can never push it out of the routed set.
    let top_exact_shard: Option<usize> = if exact_covered_any_shard != 0 {
        allowed
            .iter()
            .filter_map(|sid| {
                let i = sid as usize;
                if i < n && shard_token_cov[i] != 0 {
                    Some((i, shard_token_cov[i].count_ones(), exact_selective_score[i]))
                } else {
                    None
                }
            })
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.total_cmp(&b.2))
                    .then_with(|| match &shard_dist_m {
                        Some(dists) => dists[b.0].total_cmp(&dists[a.0]),
                        None => std::cmp::Ordering::Equal,
                    })
            })
            .map(|x| x.0)
    } else {
        None
    };

    // Closest shard matching the full maximum exact token coverage (for ambiguous queries like
    // `"Main Street"` or `"Springfield"` with a focus point / origin IP). Never triggers on a
    // shard with strictly lower token coverage (e.g. `"1600 Pennsylvania Ave, Washington DC"` from SF).
    let focus_local_shard: Option<usize> = if max_exact_cov > 0 {
        shard_dist_m.as_ref().and_then(|dists| {
            allowed
                .iter()
                .filter_map(|sid| {
                    let i = sid as usize;
                    if i < n
                        && shard_token_cov[i].count_ones() == max_exact_cov
                        && dists[i] <= 250_000.0
                    {
                        Some((i, dists[i]))
                    } else {
                        None
                    }
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|x| x.0)
        })
    } else {
        None
    };

    // Build scored candidate list.
    let mut scored: Vec<(usize, u32, f64)> = allowed
        .iter()
        .filter_map(|sid| {
            let i = sid as usize;
            if i >= n {
                return None;
            }
            let apn_bonus = if apn_union.contains(sid) { 100.0 } else { 0.0 };
            let cov = shard_token_cov[i].count_ones();
            let focus_shard_bonus = match &shard_dist_m {
                Some(dists) if max_exact_cov > 0 && cov == max_exact_cov => {
                    let dist_km = dists[i] / 1000.0;
                    1.6 / (1.0 + dist_km / 300.0)
                }
                _ => 0.0,
            };
            Some((
                i,
                cov,
                shard_selective_score[i] + apn_bonus + focus_shard_bonus,
            ))
        })
        .collect();

    scored.sort_unstable_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| match &shard_dist_m {
                Some(dists) => dists[a.0].total_cmp(&dists[b.0]),
                None => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.0.cmp(&b.0))
    });

    // If every single token missed exact lookup (e.g. heavy typos on every word like "Perl Harbor Honolul"),
    // fan out across allowed shards (up to 8, prioritized by focus_point if given).
    let best_score = scored.first().map(|s| s.2).unwrap_or(0.0);
    if best_score == 0.0 {
        let mut fallback: Vec<usize> = scored.into_iter().map(|s| s.0).collect();
        if let Some(dists) = &shard_dist_m {
            fallback.sort_unstable_by(|&a, &b| dists[a].total_cmp(&dists[b]));
        }
        fallback.truncate(8);
        return Ok(fallback);
    }

    // If a single shard covers strictly more selective weight (and no other shard covers
    // distinct un-explained tokens or APN hits), route to JUST that 1 shard!
    let mut selected = Vec::new();
    let best_cov_mask = shard_token_cov[scored[0].0];
    selected.push(scored[0].0);
    if let Some(fl) = focus_local_shard {
        if !selected.contains(&fl) {
            selected.push(fl);
        }
    }
    if let Some(te) = top_exact_shard {
        if !selected.contains(&te) {
            selected.push(te);
        }
    }

    for &(idx, cnt, sc) in scored.iter().skip(1) {
        if selected.len() >= 4 {
            break;
        }
        let has_apn = apn_union.contains(idx as u32);
        let explains_new_tokens = (shard_token_cov[idx] & !best_cov_mask) != 0;
        let is_prominent_city = prominent_admin_shards.contains(&idx) && sc >= best_score * 0.45;
        let postal_co_match = shard_has_postal[idx] && cnt >= 2 && sc >= best_score * 0.35;
        if has_apn
            || sc >= best_score * 0.75
            || is_prominent_city
            || postal_co_match
            || (explains_new_tokens && sc >= 0.45)
        {
            selected.push(idx);
        }
    }

    Ok(selected)
}

fn execute_partitioned_reverse(
    shards: &[ShardDescriptor],
    lat: f64,
    lon: f64,
    opts: &ReverseOptions,
) -> Result<ReverseResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    let mut selected: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter(|(_, sd)| {
            lat >= sd.min_lat - 0.1
                && lat <= sd.max_lat + 0.1
                && lon >= sd.min_lon - 0.1
                && lon <= sd.max_lon + 0.1
        })
        .map(|(i, _)| i)
        .collect();
    if selected.is_empty() && !shards.is_empty() {
        let nearest = (0..shards.len())
            .min_by(|&a, &b| {
                dist_to_bbox(lat, lon, &shards[a]).total_cmp(&dist_to_bbox(lat, lon, &shards[b]))
            })
            .unwrap_or(0);
        selected.push(nearest);
    }
    let routed_names: Vec<String> = selected.iter().map(|&i| shards[i].name.clone()).collect();

    let compact_budget = shards.len() > 8;
    let shard_res: Vec<Result<ReverseResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader_budget(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            compact_budget,
            |reader| execute_reverse(reader, lat, lon, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_reverse(reader, lat, lon, opts),
                )
            })
            .collect()
    };

    let mut all: Vec<ReverseResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let hierarchy_richness = |r: &ReverseResult| -> u8 {
        u8::from(r.hierarchy.country.is_some()) * 2
            + u8::from(r.hierarchy.region.is_some()) * 2
            + u8::from(r.hierarchy.postalcode.is_some())
            + u8::from(r.hierarchy.locality.is_some())
            + u8::from(r.hierarchy.macrohood.is_some())
            + u8::from(r.hierarchy.neighbourhood.is_some())
    };
    let tier_rank = |r: &ReverseResult| -> u8 {
        match r.match_type.as_str() {
            "parcel" => 0,
            "address" if r.distance_m <= 60.0 => 1,
            "poi" if r.distance_m <= 40.0 => 2,
            "address" | "poi" => 3,
            "street" => 4,
            _ => 5,
        }
    };
    all.sort_unstable_by(|a, b| {
        tier_rank(a)
            .cmp(&tier_rank(b))
            .then_with(|| a.distance_m.total_cmp(&b.distance_m))
            .then_with(|| hierarchy_richness(b).cmp(&hierarchy_richness(a)))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
    });
    let mut deduped: Vec<ReverseResult> = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|e| {
            e.source_id == cand.source_id
                || (e.name.eq_ignore_ascii_case(&cand.name)
                    && haversine_meters(e.lat, e.lon, cand.lat, cand.lon) < 50.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }

    Ok(ReverseResponse {
        lat,
        lon,
        results: deduped,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        routed_shards: routed_names,
    })
}

fn execute_partitioned_autocomplete(
    router_path: &Path,
    shards: &[ShardDescriptor],
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: text.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let n = shards.len();
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    let is_leading_hn = tokens.len() >= 2 && tokens[0].chars().all(|c| c.is_ascii_digit());
    let (probe_prefix, ctx_prefix) = if is_leading_hn {
        crate::autocomplete::split_street_and_context_prefix(&tokens[1..])
    } else {
        (tokens.join(" "), None)
    };

    let matched = with_cached_router(router_path, |router| {
        let mut bm = router.lookup_prefix_shards(&probe_prefix, 64)? & &allowed;
        if let Some(ref ctx) = ctx_prefix
            && !ctx.is_empty()
        {
            let ctx_bm = router.lookup_prefix_shards(ctx, 64)? & &allowed;
            if !ctx_bm.is_empty() {
                let inter = &bm & &ctx_bm;
                if !inter.is_empty() {
                    bm = inter;
                } else if bm.is_empty() {
                    bm = ctx_bm;
                }
            }
        }
        if bm.is_empty() && tokens.len() >= 2 && !is_leading_hn {
            bm = router.lookup_prefix_shards(&tokens[0], 32)? & &allowed;
        }
        if bm.is_empty() {
            bm = allowed.clone();
        }
        Ok(bm)
    })?;

    let mut selected: Vec<usize> = matched
        .iter()
        .map(|sid| sid as usize)
        .filter(|&i| i < n)
        .collect();
    if let Some((fla, flo)) = opts.focus_point {
        selected.sort_unstable_by(|&a, &b| {
            dist_to_bbox(fla, flo, &shards[a]).total_cmp(&dist_to_bbox(fla, flo, &shards[b]))
        });
    }
    selected.truncate(4);

    let compact_budget = shards.len() > 8;
    let shard_res: Vec<Result<SearchResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader_budget(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            compact_budget,
            |reader| execute_autocomplete(reader, text, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_autocomplete(reader, text, opts),
                )
            })
            .collect()
    };

    let mut all: Vec<SearchResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let deduped = merge_and_dedupe_autocomplete(all, limit);

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(SearchResponse {
        query: text.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: 0.0,
            texspace_dfs_ms: 0.0,
            resolve_rank_ms: total_ms,
            total_ms,
        },
        explain: None,
    })
}

fn execute_multipack_query(
    shards: &[ShardDescriptor],
    query: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t_total = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let selected: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter(|(_, sd)| {
            if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
                sd.max_lat >= min_la
                    && sd.min_lat <= max_la
                    && sd.max_lon >= min_lo
                    && sd.min_lon <= max_lo
            } else {
                true
            }
        })
        .map(|(i, _)| i)
        .collect();

    let shard_results: Vec<Result<(String, SearchResponse)>> = selected
        .par_iter()
        .map(|&idx| {
            let sd = &shards[idx];
            with_cached_reader_budget(&sd.core_path, None, true, |reader| {
                let resp = execute_query(reader, query, opts)?;
                Ok((sd.name.clone(), resp))
            })
        })
        .collect();

    let mut all_hits: Vec<SearchResult> = Vec::new();
    let mut routed_names: Vec<String> = Vec::with_capacity(selected.len());
    let mut subseq_ms = 0.0f64;
    let mut dfs_ms = 0.0f64;
    let mut rank_ms = 0.0f64;
    let mut states = 0usize;
    let mut raw_interps = 0usize;
    let mut amrs = Vec::new();

    for res in shard_results {
        let (sname, sr) = res?;
        routed_names.push(sname);
        subseq_ms = subseq_ms.max(sr.timings.subsequence_ms);
        dfs_ms = dfs_ms.max(sr.timings.texspace_dfs_ms);
        rank_ms = rank_ms.max(sr.timings.resolve_rank_ms);
        if let Some(exp) = sr.explain {
            states += exp.states_explored;
            raw_interps += exp.raw_interpretations;
            amrs.extend(exp.amrs);
        }
        all_hits.extend(sr.results);
    }

    let results = merge_and_dedupe_results(all_hits, limit);
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(SearchResponse {
        query: query.to_string(),
        results,
        timings: QueryTimingsMs {
            subsequence_ms: subseq_ms,
            texspace_dfs_ms: dfs_ms,
            resolve_rank_ms: rank_ms,
            total_ms,
        },
        explain: if opts.explain {
            Some(ExplainTrace {
                routed_shards: routed_names,
                tokens: tokenize(query),
                states_explored: states,
                raw_interpretations: raw_interps,
                amrs,
            })
        } else {
            None
        },
    })
}

fn execute_multipack_autocomplete(
    shards: &[ShardDescriptor],
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let shard_res: Vec<Result<SearchResponse>> = shards
        .par_iter()
        .map(|sd| {
            with_cached_reader_budget(&sd.core_path, None, true, |reader| {
                execute_autocomplete(reader, text, opts)
            })
        })
        .collect();
    let mut all = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let deduped = merge_and_dedupe_autocomplete(all, limit);
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(SearchResponse {
        query: text.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: 0.0,
            texspace_dfs_ms: 0.0,
            resolve_rank_ms: total_ms,
            total_ms,
        },
        explain: None,
    })
}

fn dist_to_bbox(lat: f64, lon: f64, sd: &ShardDescriptor) -> f64 {
    let clamped_lat = lat.clamp(sd.min_lat, sd.max_lat);
    let clamped_lon = lon.clamp(sd.min_lon, sd.max_lon);
    haversine_meters(lat, lon, clamped_lat, clamped_lon)
}
