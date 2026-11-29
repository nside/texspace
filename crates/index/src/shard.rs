use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use roaring::RoaringBitmap;
use rusqlite::types::ValueRef;
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use texspace_text::{decode_roaring, encode_roaring};
use tracing::info;

use crate::schema::{
    apply_build_pragmas, apply_read_pragmas, create_router_tables, finalize_router_build,
    ROUTER_SCHEMA_VERSION,
};

const ROUTER_ATTR_CACHE_CAP: usize = 16_384;

#[derive(Clone, Debug)]
pub struct ShardInput {
    pub name: String,
    pub core_path: PathBuf,
    pub parcels_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShardDescriptor {
    pub shard_id: u32,
    pub name: String,
    pub core_path: PathBuf,
    pub parcels_path: Option<PathBuf>,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub entities: i64,
    pub attributes: i64,
    pub parcels: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RouterBuildReport {
    pub shards: usize,
    pub distinct_attributes: usize,
    pub distinct_apns: usize,
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

/// Build a lightweight global `router.db` (v2) mapping every normalized attribute and APN/TMK
/// across an unlimited number of geographic shards (`u32` shard IDs) into compressed
/// `RoaringBitmap` BLOBs.
pub fn build_router_db(shards: &[ShardInput], out_router_path: &Path) -> Result<RouterBuildReport> {
    let t0 = Instant::now();
    if shards.is_empty() {
        bail!("cannot build router.db with zero shards");
    }

    if out_router_path.exists() {
        std::fs::remove_file(out_router_path)?;
    }
    if let Some(parent) = out_router_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let router_dir = out_router_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    let mut attr_masks: HashMap<String, RoaringBitmap> = HashMap::new();
    let mut apn_masks: HashMap<String, RoaringBitmap> = HashMap::new();
    let mut descriptors: Vec<ShardDescriptor> = Vec::with_capacity(shards.len());

    for (idx, shard) in shards.iter().enumerate() {
        let shard_id = idx as u32;
        let core = Connection::open_with_flags(&shard.core_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening shard core.db {}", shard.core_path.display()))?;

        // Read metadata bbox + counts
        let meta = read_meta_map(&core)?;
        let entities = meta
            .get("entities")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let attributes = meta
            .get("attributes")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let (min_lat, min_lon, max_lat, max_lon) = match (
            meta.get("min_lat").and_then(|s| s.parse::<f64>().ok()),
            meta.get("min_lon").and_then(|s| s.parse::<f64>().ok()),
            meta.get("max_lat").and_then(|s| s.parse::<f64>().ok()),
            meta.get("max_lon").and_then(|s| s.parse::<f64>().ok()),
        ) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            _ => compute_entity_bbox(&core)?,
        };

        // Accumulate attribute -> RoaringBitmap of shard IDs
        {
            let mut stmt = core.prepare("SELECT norm FROM attributes")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = r?;
                attr_masks.entry(norm).or_default().insert(shard_id);
            }
        }

        // Accumulate APN -> RoaringBitmap of shard IDs (from separate parcels.db if provided, else core.db)
        let mut parcels_count = 0i64;
        let parcels_path_resolved = shard.parcels_path.clone().or_else(|| {
            shard
                .core_path
                .parent()
                .map(|d| d.join("parcels.db"))
                .filter(|p| p.exists())
        });
        let p_conn_owned = match &parcels_path_resolved {
            Some(pp) => Some(Connection::open_with_flags(pp, OpenFlags::SQLITE_OPEN_READ_ONLY)?),
            None => None,
        };
        let p_conn = p_conn_owned.as_ref().unwrap_or(&core);
        if let Ok(mut stmt) = p_conn.prepare("SELECT DISTINCT apn_norm FROM parcels") {
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let apn = r?;
                if !apn.is_empty() {
                    apn_masks.entry(apn).or_default().insert(shard_id);
                    parcels_count += 1;
                }
            }
        }

        let core_stored = make_relative_or_abs(router_dir, &shard.core_path);
        let parcels_stored = parcels_path_resolved
            .as_ref()
            .map(|p| make_relative_or_abs(router_dir, p));

        descriptors.push(ShardDescriptor {
            shard_id,
            name: shard.name.clone(),
            core_path: core_stored,
            parcels_path: parcels_stored,
            min_lat,
            min_lon,
            max_lat,
            max_lon,
            entities,
            attributes,
            parcels: parcels_count,
        });
    }

    // Pre-sort for dense WITHOUT ROWID insertion
    let mut attr_rows: Vec<(String, RoaringBitmap)> = attr_masks.into_iter().collect();
    attr_rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut apn_rows: Vec<(String, RoaringBitmap)> = apn_masks.into_iter().collect();
    apn_rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut out = Connection::open(out_router_path)
        .with_context(|| format!("creating router.db {}", out_router_path.display()))?;
    apply_build_pragmas(&out)?;
    create_router_tables(&out)?;

    {
        let tx = out.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO shards (shard_id, name, core_path, parcels_path, min_lat, min_lon, max_lat, max_lon, entities, attributes, parcels)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for d in &descriptors {
                stmt.execute(params![
                    d.shard_id as i64,
                    &d.name,
                    d.core_path.to_string_lossy().as_ref(),
                    d.parcels_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    d.min_lat,
                    d.min_lon,
                    d.max_lat,
                    d.max_lon,
                    d.entities,
                    d.attributes,
                    d.parcels,
                ])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO attr_shards (norm, shard_mask) VALUES (?1, ?2)")?;
            for (norm, bm) in &attr_rows {
                let blob = encode_roaring(bm);
                stmt.execute(params![norm, blob])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO apn_shards (apn_norm, shard_mask) VALUES (?1, ?2)")?;
            for (apn, bm) in &apn_rows {
                let blob = encode_roaring(bm);
                stmt.execute(params![apn, blob])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
            stmt.execute(params!["schema_version", ROUTER_SCHEMA_VERSION])?;
            stmt.execute(params!["mask_encoding", "roaring"])?;
            stmt.execute(params!["kind", "router"])?;
            stmt.execute(params!["shards", descriptors.len().to_string()])?;
            stmt.execute(params!["distinct_attributes", attr_rows.len().to_string()])?;
            stmt.execute(params!["distinct_apns", apn_rows.len().to_string()])?;
        }
        tx.commit()?;
    }

    finalize_router_build(&out)?;
    drop(out);

    let db_size_bytes = std::fs::metadata(out_router_path)?.len();
    let report = RouterBuildReport {
        shards: descriptors.len(),
        distinct_attributes: attr_rows.len(),
        distinct_apns: apn_rows.len(),
        db_size_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    };
    info!(?report, "router.db v2 (RoaringBitmap) build complete");
    Ok(report)
}

/// Read-only handle to a `router.db` used to route queries to 1–N geographic shards.
/// Supports both v2 (`RoaringBitmap` BLOB, unlimited shards) and legacy v1 (`u64` integer bitmask).
pub struct RouterReader {
    conn: Connection,
    base_dir: PathBuf,
    shards: Vec<ShardDescriptor>,
    attr_cache: RefCell<HashMap<String, Option<RoaringBitmap>>>,
}

impl RouterReader {
    /// Detect whether `path` is a partitioned index directory (containing `router.db`) or a `router.db` file.
    pub fn resolve_router_path(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            let candidate = path.join("router.db");
            if candidate.exists() {
                return Some(candidate);
            }
            return None;
        }
        if path.is_file() {
            if let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
                let kind: Result<String, _> =
                    conn.query_row("SELECT val FROM meta WHERE key = 'kind'", [], |r| r.get(0));
                if kind.as_deref() == Ok("router") {
                    return Some(path.to_path_buf());
                }
            }
        }
        None
    }

    pub fn open(router_path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            router_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening router.db {}", router_path.display()))?;
        apply_read_pragmas(&conn)?;

        let base_dir = router_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let mut shards = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT shard_id, name, core_path, parcels_path, min_lat, min_lon, max_lat, max_lon, entities, attributes, parcels
                 FROM shards ORDER BY shard_id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                let core_raw: String = r.get(2)?;
                let parcels_raw: String = r.get(3)?;
                let core_path = resolve_path(&base_dir, &core_raw);
                let parcels_path = if parcels_raw.is_empty() {
                    None
                } else {
                    Some(resolve_path(&base_dir, &parcels_raw))
                };
                Ok(ShardDescriptor {
                    shard_id: r.get::<_, i64>(0)? as u32,
                    name: r.get(1)?,
                    core_path,
                    parcels_path,
                    min_lat: r.get(4)?,
                    min_lon: r.get(5)?,
                    max_lat: r.get(6)?,
                    max_lon: r.get(7)?,
                    entities: r.get(8)?,
                    attributes: r.get(9)?,
                    parcels: r.get(10)?,
                })
            })?;
            for r in rows {
                shards.push(r?);
            }
        }

        Ok(Self {
            conn,
            base_dir,
            shards,
            attr_cache: RefCell::new(HashMap::with_capacity(2048)),
        })
    }

    pub fn shards(&self) -> &[ShardDescriptor] {
        &self.shards
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn read_meta(&self) -> Result<HashMap<String, String>> {
        read_meta_map(&self.conn)
    }

    /// Look up `norm -> RoaringBitmap` of shard IDs for a batch of normalized subsequence strings.
    /// Uses an in-memory hot cache for sub-microsecond repeated routing on common cities/states/ZIPs.
    pub fn lookup_attr_shards(&self, norms: &[String]) -> Result<HashMap<String, RoaringBitmap>> {
        let mut out = HashMap::new();
        if norms.is_empty() {
            return Ok(out);
        }

        let mut misses: Vec<&String> = Vec::new();
        {
            let cache = self.attr_cache.borrow();
            for n in norms {
                if let Some(cached) = cache.get(n) {
                    if let Some(bm) = cached {
                        out.insert(n.clone(), bm.clone());
                    }
                } else {
                    misses.push(n);
                }
            }
        }

        if misses.is_empty() {
            return Ok(out);
        }

        let mut fetched: HashMap<String, RoaringBitmap> = HashMap::new();
        for chunk in misses.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT norm, shard_mask FROM attr_shards WHERE norm IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                let norm: String = r.get(0)?;
                let bm = decode_shard_mask_col(r.get_ref(1)?)?;
                Ok((norm, bm))
            })?;
            for r in rows {
                let (n, bm) = r?;
                fetched.insert(n, bm);
            }
        }

        let mut cache = self.attr_cache.borrow_mut();
        if cache.len() + misses.len() > ROUTER_ATTR_CACHE_CAP {
            cache.clear();
        }
        for n in misses {
            if let Some(bm) = fetched.remove(n) {
                cache.insert(n.clone(), Some(bm.clone()));
                out.insert(n.clone(), bm);
            } else {
                cache.insert(n.clone(), None);
            }
        }

        Ok(out)
    }

    /// Look up `apn_norm -> RoaringBitmap` of shard IDs for candidate APN/TMK tokens.
    pub fn lookup_apn_shards(&self, apns: &[String]) -> Result<HashMap<String, RoaringBitmap>> {
        let mut out = HashMap::new();
        if apns.is_empty() {
            return Ok(out);
        }
        for chunk in apns.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT apn_norm, shard_mask FROM apn_shards WHERE apn_norm IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                let apn: String = r.get(0)?;
                let bm = decode_shard_mask_col(r.get_ref(1)?)?;
                Ok((apn, bm))
            })?;
            for r in rows {
                let (a, bm) = r?;
                out.insert(a, bm);
            }
        }
        Ok(out)
    }

    /// Fast B-tree prefix range scan on `attr_shards(norm)` returning the union `RoaringBitmap`
    /// of shard IDs for autocomplete shard routing (`< 0.05 ms`).
    pub fn lookup_prefix_shards(&self, prefix: &str, limit: usize) -> Result<RoaringBitmap> {
        let mut union = RoaringBitmap::new();
        if prefix.is_empty() || limit == 0 {
            return Ok(union);
        }
        let mut bytes = prefix.as_bytes().to_vec();
        let upper = loop {
            match bytes.pop() {
                Some(last) if last < 0x7f => {
                    bytes.push(last + 1);
                    break String::from_utf8(bytes).ok();
                }
                Some(_) => continue,
                None => break None,
            }
        };
        let Some(upper) = upper else {
            return Ok(union);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT shard_mask FROM attr_shards WHERE norm >= ?1 AND norm < ?2 LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![prefix, upper, limit as i64], |r| {
            decode_shard_mask_col(r.get_ref(0)?)
        })?;
        for r in rows {
            union |= r?;
        }
        Ok(union)
    }

    /// Backwards-compatible `u64` view over `lookup_attr_shards` (for callers with <= 64 shards).
    pub fn lookup_attr_masks(&self, norms: &[String]) -> Result<HashMap<String, u64>> {
        Ok(self
            .lookup_attr_shards(norms)?
            .into_iter()
            .map(|(k, bm)| (k, roaring_to_u64_mask(&bm)))
            .collect())
    }

    /// Backwards-compatible `u64` view over `lookup_apn_shards`.
    pub fn lookup_apn_masks(&self, apns: &[String]) -> Result<HashMap<String, u64>> {
        Ok(self
            .lookup_apn_shards(apns)?
            .into_iter()
            .map(|(k, bm)| (k, roaring_to_u64_mask(&bm)))
            .collect())
    }

    /// Backwards-compatible `u64` view over `lookup_prefix_shards`.
    pub fn lookup_prefix_shard_mask(&self, prefix: &str, limit: usize) -> Result<u64> {
        Ok(roaring_to_u64_mask(&self.lookup_prefix_shards(prefix, limit)?))
    }
}

/// Decode a `shard_mask` column supporting both v2 (`RoaringBitmap` BLOB) and legacy v1 (`i64` bitmask).
pub fn decode_shard_mask_col(val: ValueRef<'_>) -> rusqlite::Result<RoaringBitmap> {
    match val {
        ValueRef::Blob(bytes) => decode_roaring(bytes).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, e.into())
        }),
        ValueRef::Integer(bits) => {
            let mut bm = RoaringBitmap::new();
            let mut m = bits as u64;
            while m != 0 {
                let tz = m.trailing_zeros();
                bm.insert(tz);
                m &= m - 1;
            }
            Ok(bm)
        }
        _ => Ok(RoaringBitmap::new()),
    }
}

fn roaring_to_u64_mask(bm: &RoaringBitmap) -> u64 {
    let mut mask = 0u64;
    for id in bm.iter() {
        if id < 64 {
            mask |= 1u64 << id;
        }
    }
    mask
}

fn read_meta_map(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let mut stmt = conn.prepare("SELECT key, val FROM meta")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for r in rows {
        let (k, v) = r?;
        map.insert(k, v);
    }
    Ok(map)
}

fn compute_entity_bbox(conn: &Connection) -> Result<(f64, f64, f64, f64)> {
    conn.query_row(
        "SELECT MIN(lat), MIN(lon), MAX(lat), MAX(lon) FROM entities WHERE layer >= 2",
        [],
        |r| {
            Ok((
                r.get::<_, Option<f64>>(0)?.unwrap_or(-90.0),
                r.get::<_, Option<f64>>(1)?.unwrap_or(-180.0),
                r.get::<_, Option<f64>>(2)?.unwrap_or(90.0),
                r.get::<_, Option<f64>>(3)?.unwrap_or(180.0),
            ))
        },
    )
    .map_err(Into::into)
}

fn make_relative_or_abs(base_dir: &Path, target: &Path) -> PathBuf {
    let base_abs = std::fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());
    let target_abs = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    target_abs
        .strip_prefix(&base_abs)
        .map(Path::to_path_buf)
        .unwrap_or(target_abs)
}

fn resolve_path(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roaring_router_supports_over_1000_shards_and_legacy_v1() {
        let mut bm = RoaringBitmap::new();
        bm.insert(0);
        bm.insert(65);
        bm.insert(512);
        bm.insert(1024);
        let blob = encode_roaring(&bm);
        let decoded = decode_shard_mask_col(ValueRef::Blob(&blob)).unwrap();
        assert_eq!(decoded.len(), 4);
        assert!(decoded.contains(0));
        assert!(decoded.contains(65));
        assert!(decoded.contains(512));
        assert!(decoded.contains(1024));

        // Legacy v1 integer bitmask (`(1 << 0) | (1 << 5)`) decodes cleanly into RoaringBitmap.
        let legacy = decode_shard_mask_col(ValueRef::Integer((1 << 0) | (1 << 5))).unwrap();
        assert_eq!(legacy.len(), 2);
        assert!(legacy.contains(0));
        assert!(legacy.contains(5));
    }
}
