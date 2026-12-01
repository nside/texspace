//! Thread-local LRU-bounded SQLite reader and metadata caches.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Result;
use texspace_index::{GeoIpReader, IndexReader, OsmDeltaStore, RouterReader, TimezoneReader};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    pub(super) len: u64,
    modified: Option<SystemTime>,
    ino: u64,
}

pub(super) fn file_fingerprint(path: &Path) -> FileFingerprint {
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

pub(crate) fn with_cached_tombstones<T>(delta_path: &Path, f: impl FnOnce(&HashSet<String>) -> T) -> T {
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

