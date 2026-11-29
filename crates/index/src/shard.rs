use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::schema::{
    apply_build_pragmas, apply_read_pragmas, create_router_tables, finalize_router_build,
    SCHEMA_VERSION,
};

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

/// Build a lightweight global `router.db` mapping every normalized attribute and APN/TMK across
/// up to 62 geographic shards into a single 64-bit `shard_mask`.
pub fn build_router_db(shards: &[ShardInput], out_router_path: &Path) -> Result<RouterBuildReport> {
    let t0 = Instant::now();
    if shards.is_empty() {
        bail!("cannot build router.db with zero shards");
    }
    if shards.len() > 62 {
        bail!("router.db supports up to 62 shards (got {})", shards.len());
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

    let mut attr_masks: HashMap<String, i64> = HashMap::new();
    let mut apn_masks: HashMap<String, i64> = HashMap::new();
    let mut descriptors: Vec<ShardDescriptor> = Vec::with_capacity(shards.len());

    for (idx, shard) in shards.iter().enumerate() {
        let bit = 1i64 << idx;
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

        // Accumulate attribute -> shard_mask
        {
            let mut stmt = core.prepare("SELECT norm FROM attributes")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = r?;
                *attr_masks.entry(norm).or_insert(0) |= bit;
            }
        }

        // Accumulate APN -> shard_mask (from separate parcels.db if provided, else core.db)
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
                    *apn_masks.entry(apn).or_insert(0) |= bit;
                    parcels_count += 1;
                }
            }
        }

        let core_stored = make_relative_or_abs(router_dir, &shard.core_path);
        let parcels_stored = parcels_path_resolved
            .as_ref()
            .map(|p| make_relative_or_abs(router_dir, p));

        descriptors.push(ShardDescriptor {
            shard_id: idx as u32,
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
    let mut attr_rows: Vec<(String, i64)> = attr_masks.into_iter().collect();
    attr_rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut apn_rows: Vec<(String, i64)> = apn_masks.into_iter().collect();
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
            for (norm, mask) in &attr_rows {
                stmt.execute(params![norm, mask])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO apn_shards (apn_norm, shard_mask) VALUES (?1, ?2)")?;
            for (apn, mask) in &apn_rows {
                stmt.execute(params![apn, mask])?;
            }
        }
        {
            let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
            stmt.execute(params!["schema_version", SCHEMA_VERSION])?;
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
    info!(?report, "router.db build complete");
    Ok(report)
}

/// Read-only handle to a `router.db` used to route queries to 1–N geographic shards.
pub struct RouterReader {
    conn: Connection,
    base_dir: PathBuf,
    shards: Vec<ShardDescriptor>,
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
        })
    }

    pub fn shards(&self) -> &[ShardDescriptor] {
        &self.shards
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Look up `norm -> shard_mask` for a batch of normalized subsequence strings.
    pub fn lookup_attr_masks(&self, norms: &[String]) -> Result<HashMap<String, u64>> {
        let mut out = HashMap::new();
        if norms.is_empty() {
            return Ok(out);
        }
        for chunk in norms.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT norm, shard_mask FROM attr_shards WHERE norm IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })?;
            for r in rows {
                let (n, m) = r?;
                out.insert(n, m);
            }
        }
        Ok(out)
    }

    /// Look up `apn_norm -> shard_mask` for candidate APN/TMK tokens.
    pub fn lookup_apn_masks(&self, apns: &[String]) -> Result<HashMap<String, u64>> {
        let mut out = HashMap::new();
        if apns.is_empty() {
            return Ok(out);
        }
        for chunk in apns.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT apn_norm, shard_mask FROM apn_shards WHERE apn_norm IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })?;
            for r in rows {
                let (a, m) = r?;
                out.insert(a, m);
            }
        }
        Ok(out)
    }

    /// Fast B-tree prefix range scan on `attr_shards(norm)` returning the union shard bitmask
    /// for autocomplete shard routing (`< 0.05 ms`).
    pub fn lookup_prefix_shard_mask(&self, prefix: &str, limit: usize) -> Result<u64> {
        if prefix.is_empty() || limit == 0 {
            return Ok(0);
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
            return Ok(0);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT shard_mask FROM attr_shards WHERE norm >= ?1 AND norm < ?2 LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![prefix, upper, limit as i64], |r| {
            Ok(r.get::<_, i64>(0)? as u64)
        })?;
        let mut mask = 0u64;
        for r in rows {
            mask |= r?;
        }
        Ok(mask)
    }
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
