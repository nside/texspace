use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use geo::{Geometry, Point};
use roaring::RoaringBitmap;
use rusqlite::types::ValueRef;
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use texspace_ingest::geonames::GeonamesCity;
use texspace_ingest::{Layer, RawEntity, Source};
use texspace_spatial::cover::cover_point;
use texspace_spatial::wkb::encode_wkb;
use texspace_spatial::{cell_to_sqlite_i64, haversine_meters, Footprint, S2Footprint};
use texspace_text::{
    decode_roaring, encode_roaring, enumerate_subsequences, extract_trigrams,
    is_eligible_for_fuzzy, normalize_attribute, score_fuzzy_similarity, TrigramIndexBuilder,
};
use tracing::info;

use crate::schema::{
    apply_build_pragmas, apply_read_pragmas, create_router_tables, finalize_router_build,
    ROUTER_SCHEMA_VERSION,
};

const ROUTER_ATTR_CACHE_CAP: usize = 24_576;
const MAX_TOP_SHARD_HINTS: usize = 6;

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
    pub admin_places: usize,
    pub admin_trigrams: usize,
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

/// Decoded entry for an attribute in `router.db`:
/// `shards` is the full `RoaringBitmap` of shard IDs; `top_shards` carries up to 6
/// `(shard_id, max_prominence_u8)` hints for multi-shard disambiguation (`"Paris"` -> France first).
#[derive(Clone, Debug)]
pub struct AttrShardEntry {
    pub shards: RoaringBitmap,
    pub top_shards: Vec<(u32, u8)>,
}

/// Build a lightweight planet-scale global `router.db` (v3) mapping:
///   1. Every normalized attribute -> compressed `RoaringBitmap` of shard IDs + `top_shards` prominence hints.
///   2. Every APN/TMK -> `RoaringBitmap` of shard IDs.
///   3. Compact Global Admin & Major Landmark Trigram Index (`admin_places` + `admin_trigrams`) so
///      even 100%-typo queries (`"Londn"`, `"Tokio"`, `"Munchenn"`) pinpoint the right shards in `< 0.5 ms`
///      across 300+ global shards.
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
    // Track `(norm -> Vec<(shard_id, pop_u8)>)` for admin places & major landmarks so ambiguous
    // global names (`"paris"`, `"london"`, `"san jose"`) carry deterministic prominence hints.
    let mut prominence_map: HashMap<String, Vec<(u32, u8)>> = HashMap::new();
    let mut admin_places: Vec<(u32, String, u32, f32)> = Vec::new(); // (place_id, norm, shard_id, pop)
    let mut admin_trigrams = TrigramIndexBuilder::new();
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

        // 1. Accumulate attribute -> RoaringBitmap of shard IDs
        {
            let mut stmt = core.prepare("SELECT norm FROM attributes")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for r in rows {
                let norm = r?;
                attr_masks.entry(norm).or_default().insert(shard_id);
            }
        }

        // 2. Scan admin places + prominent landmarks for global prominence hints & fuzzy admin trigrams.
        //    Uses compact `admin_attrs` (includes dual-script aliases like "tokyo" for "東京都")
        //    when present, with automatic fallback to `entities` for older v1/v2 shards.
        {
            let mut shard_admin_best: HashMap<String, f32> = HashMap::new();
            let has_admin_attrs = core
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='admin_attrs'",
                    [],
                    |_| Ok(()),
                )
                .is_ok();
            let admin_rows_iter: Vec<(String, i64, f32)> = if has_admin_attrs {
                let mut stmt = core.prepare("SELECT norm, layer, pop FROM admin_attrs")?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, f64>(2)? as f32,
                    ))
                })?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            } else {
                let mut stmt = core.prepare(
                    "SELECT name, layer, popularity FROM entities
                     WHERE layer IN (0, 1, 2, 3, 4)
                        OR (layer IN (8, 10) AND popularity >= 0.70)",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        normalize_attribute(&r.get::<_, String>(0)?),
                        r.get::<_, i64>(1)?,
                        r.get::<_, f64>(2)? as f32,
                    ))
                })?;
                let mut v = Vec::new();
                for r in rows {
                    v.push(r?);
                }
                v
            };

            for (norm, layer, pop) in admin_rows_iter {
                if norm.is_empty() {
                    continue;
                }
                // Give Country/Region/Locality a crisp administrative prominence boost so
                // major cities/countries dominate small towns/streets with the same name.
                let admin_score = match layer {
                    0 => (pop * 0.5 + 0.50).min(1.0),
                    1 => (pop * 0.55 + 0.42).min(1.0),
                    3 => (pop * 0.70 + 0.25).min(1.0),
                    2 | 4 => (pop * 0.65 + 0.15).min(1.0),
                    _ => (pop * 0.75).min(0.90),
                };
                shard_admin_best
                    .entry(norm)
                    .and_modify(|p| {
                        if admin_score > *p {
                            *p = admin_score;
                        }
                    })
                    .or_insert(admin_score);
            }

            for (norm, best_pop) in shard_admin_best {
                let pop_u8 = (best_pop.clamp(0.0, 1.0) * 255.0).round() as u8;
                prominence_map
                    .entry(norm.clone())
                    .or_default()
                    .push((shard_id, pop_u8));
                if is_eligible_for_fuzzy(&norm) {
                    admin_places.push((0, norm, shard_id, best_pop));
                }
            }
        }

        // 3. Accumulate APN -> RoaringBitmap of shard IDs (from separate parcels.db if provided, else core.db)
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

    // Assign global `place_id` in descending prominence -> shortest name order so major world
    // cities (Tokyo, London, Paris, Berlin, New York) always appear first in every admin trigram
    // posting list and are never crowded out during fuzzy candidate truncation.
    admin_places.sort_unstable_by(|a, b| {
        b.3.total_cmp(&a.3)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (idx, row) in admin_places.iter_mut().enumerate() {
        let pid = idx as u32;
        row.0 = pid;
        admin_trigrams.insert(pid, &row.1);
    }

    let trigram_rows = admin_trigrams.into_sorted_entries();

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
            let mut stmt = tx.prepare(
                "INSERT INTO attr_shards (norm, shard_mask, top_shards) VALUES (?1, ?2, ?3)",
            )?;
            for (norm, bm) in &attr_rows {
                let blob = encode_roaring(bm);
                let top_blob = if bm.len() > 1 {
                    if let Some(mut hints) = prominence_map.remove(norm) {
                        hints.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                        hints.truncate(MAX_TOP_SHARD_HINTS);
                        encode_top_shards(&hints)
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                };
                stmt.execute(params![norm, blob, top_blob])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT INTO apn_shards (apn_norm, shard_mask) VALUES (?1, ?2)")?;
            for (apn, bm) in &apn_rows {
                let blob = encode_roaring(bm);
                stmt.execute(params![apn, blob])?;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT INTO admin_places (place_id, norm, shard_id, pop) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (pid, norm, sid, pop) in &admin_places {
                stmt.execute(params![*pid as i64, norm, *sid as i64, *pop as f64])?;
            }
        }
        {
            let mut stmt =
                tx.prepare("INSERT INTO admin_trigrams (gram, postings) VALUES (?1, ?2)")?;
            for (gram, bm) in &trigram_rows {
                let blob = encode_roaring(bm);
                stmt.execute(params![*gram as i64, blob])?;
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
            stmt.execute(params!["admin_places", admin_places.len().to_string()])?;
            stmt.execute(params!["admin_trigrams", trigram_rows.len().to_string()])?;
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
        admin_places: admin_places.len(),
        admin_trigrams: trigram_rows.len(),
        db_size_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    };
    info!(?report, "router.db v3 (RoaringBitmap + prominence + admin trigrams) build complete");
    Ok(report)
}

/// Read-only handle to a `router.db` used to route queries across 1–1,000+ geographic shards.
/// Backwards-compatible across v1 (`u64`), v2 (`RoaringBitmap`), and v3 (`RoaringBitmap` + prominence + admin trigrams).
pub struct RouterReader {
    conn: Connection,
    base_dir: PathBuf,
    shards: Vec<ShardDescriptor>,
    has_top_shards: bool,
    has_admin_trigrams: bool,
    attr_cache: RefCell<HashMap<String, Option<AttrShardEntry>>>,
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

        let mut has_top_shards = false;
        if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(attr_shards)") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                for name in rows.flatten() {
                    if name == "top_shards" {
                        has_top_shards = true;
                    }
                }
            }
        }
        let has_admin_trigrams: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'admin_trigrams'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;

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
            has_top_shards,
            has_admin_trigrams,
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

    /// Look up `norm -> AttrShardEntry` (`RoaringBitmap` + `top_shards` prominence hints) with hot caching.
    pub fn lookup_attr_entries(&self, norms: &[String]) -> Result<HashMap<String, AttrShardEntry>> {
        let mut out = HashMap::new();
        if norms.is_empty() {
            return Ok(out);
        }

        let mut misses: Vec<&String> = Vec::new();
        {
            let cache = self.attr_cache.borrow();
            for n in norms {
                if let Some(cached) = cache.get(n) {
                    if let Some(entry) = cached {
                        out.insert(n.clone(), entry.clone());
                    }
                } else {
                    misses.push(n);
                }
            }
        }

        if misses.is_empty() {
            return Ok(out);
        }

        let mut fetched: HashMap<String, AttrShardEntry> = HashMap::new();
        for chunk in misses.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            if self.has_top_shards {
                let sql = format!(
                    "SELECT norm, shard_mask, top_shards FROM attr_shards WHERE norm IN ({ph})"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    let norm: String = r.get(0)?;
                    let bm = decode_shard_mask_col(r.get_ref(1)?)?;
                    let top_blob: Vec<u8> = r.get(2).unwrap_or_default();
                    let top_shards = decode_top_shards(&top_blob);
                    Ok((norm, AttrShardEntry { shards: bm, top_shards }))
                })?;
                for r in rows {
                    let (n, entry) = r?;
                    fetched.insert(n, entry);
                }
            } else {
                let sql = format!("SELECT norm, shard_mask FROM attr_shards WHERE norm IN ({ph})");
                let mut stmt = self.conn.prepare(&sql)?;
                let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    let norm: String = r.get(0)?;
                    let bm = decode_shard_mask_col(r.get_ref(1)?)?;
                    Ok((
                        norm,
                        AttrShardEntry {
                            shards: bm,
                            top_shards: Vec::new(),
                        },
                    ))
                })?;
                for r in rows {
                    let (n, entry) = r?;
                    fetched.insert(n, entry);
                }
            }
        }

        let mut cache = self.attr_cache.borrow_mut();
        if cache.len() + misses.len() > ROUTER_ATTR_CACHE_CAP {
            cache.clear();
        }
        for n in misses {
            if let Some(entry) = fetched.remove(n) {
                cache.insert(n.clone(), Some(entry.clone()));
                out.insert(n.clone(), entry);
            } else {
                cache.insert(n.clone(), None);
            }
        }

        Ok(out)
    }

    /// Look up `norm -> RoaringBitmap` of shard IDs (thin view over `lookup_attr_entries`).
    pub fn lookup_attr_shards(&self, norms: &[String]) -> Result<HashMap<String, RoaringBitmap>> {
        Ok(self
            .lookup_attr_entries(norms)?
            .into_iter()
            .map(|(k, e)| (k, e.shards))
            .collect())
    }

    /// Global fuzzy admin/landmark shard lookup using `admin_trigrams` + `admin_places` (`< 0.5 ms`).
    /// Used when all tokens missed exact lookup (`"Tokio"`, `"Londn"`) OR when uncovered location
    /// tokens remain in a noisy query (`"10 Downing St Londn"` across 300 global shards).
    pub fn fuzzy_lookup_admin_shards(
        &self,
        tokens: &[String],
        allowed: &RoaringBitmap,
        max_shards: usize,
    ) -> Result<Vec<(u32, f64)>> {
        if !self.has_admin_trigrams || tokens.is_empty() || max_shards == 0 {
            return Ok(Vec::new());
        }
        let subseqs = enumerate_subsequences(tokens, 3);
        let probes: Vec<&str> = subseqs
            .iter()
            .map(|s| s.text.as_str())
            .filter(|t| is_eligible_for_fuzzy(t))
            .collect();
        if probes.is_empty() {
            return Ok(Vec::new());
        }

        let mut all_grams: Vec<u32> = Vec::new();
        let probe_grams: Vec<(&str, Vec<u32>)> = probes
            .into_iter()
            .map(|p| {
                let g = extract_trigrams(p);
                all_grams.extend_from_slice(&g);
                (p, g)
            })
            .collect();
        all_grams.sort_unstable();
        all_grams.dedup();
        if all_grams.is_empty() {
            return Ok(Vec::new());
        }

        let mut gram_postings: HashMap<u32, RoaringBitmap> = HashMap::new();
        for chunk in all_grams.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT gram, postings FROM admin_trigrams WHERE gram IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|&g| g as i64)),
                |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, Vec<u8>>(1)?)),
            )?;
            for r in rows {
                let (gram, bytes) = r?;
                if let Ok(bm) = decode_roaring(&bytes) {
                    gram_postings.insert(gram, bm);
                }
            }
        }
        if gram_postings.is_empty() {
            return Ok(Vec::new());
        }

        // Accumulate candidate place_ids per probe via trigram overlap count.
        // Because `place_id` is assigned in descending global prominence order (`pop DESC`),
        // scanning up to the first 45,000 IDs of each trigram posting list stays sub-millisecond
        // even across 3.6M+ planet-scale admin places while NEVER dropping major world cities!
        let mut cand_pids: Vec<u32> = Vec::new();
        let mut probe_cands: Vec<(&str, Vec<u32>)> = Vec::new();
        for (probe, grams) in &probe_grams {
            if grams.is_empty() {
                continue;
            }
            let min_overlap = ((grams.len() as f64) * 0.45).floor().max(2.0) as u32;
            let mut counts: HashMap<u32, u32> = HashMap::new();
            for &g in grams {
                if let Some(bm) = gram_postings.get(&g) {
                    for pid in bm.iter().take(45_000) {
                        *counts.entry(pid).or_insert(0) += 1;
                    }
                }
            }
            let mut top: Vec<(u32, u32)> = counts
                .into_iter()
                .filter(|&(_, c)| c >= min_overlap)
                .collect();
            top.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            top.truncate(120);
            let pids: Vec<u32> = top.into_iter().map(|(pid, _)| pid).collect();
            cand_pids.extend_from_slice(&pids);
            probe_cands.push((*probe, pids));
        }

        cand_pids.sort_unstable();
        cand_pids.dedup();
        if cand_pids.is_empty() {
            return Ok(Vec::new());
        }

        let mut places: HashMap<u32, (String, u32, f64)> = HashMap::new();
        for chunk in cand_pids.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql =
                format!("SELECT place_id, norm, shard_id, pop FROM admin_places WHERE place_id IN ({ph})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|&id| id as i64)),
                |r| {
                    Ok((
                        r.get::<_, i64>(0)? as u32,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)? as u32,
                        r.get::<_, f64>(3)?,
                    ))
                },
            )?;
            for r in rows {
                let (pid, norm, sid, pop) = r?;
                places.insert(pid, (norm, sid, pop));
            }
        }

        let mut shard_scores: HashMap<u32, f64> = HashMap::new();
        for (probe, pids) in probe_cands {
            for pid in pids {
                if let Some((norm, sid, pop)) = places.get(&pid) {
                    if !allowed.contains(*sid) {
                        continue;
                    }
                    let sim = score_fuzzy_similarity(probe, norm);
                    if sim >= 0.78 {
                        let sc = sim * 2.0 + (*pop) * 0.6;
                        shard_scores
                            .entry(*sid)
                            .and_modify(|v| {
                                if sc > *v {
                                    *v = sc;
                                }
                            })
                            .or_insert(sc);
                    }
                }
            }
        }

        let mut ranked: Vec<(u32, f64)> = shard_scores.into_iter().collect();
        ranked.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(max_shards);
        Ok(ranked)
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
    /// of shard IDs plus max prominence hints (`shard_id -> max pop_u8`) for autocomplete routing.
    pub fn lookup_prefix_shards_with_hints(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<(RoaringBitmap, HashMap<u32, u8>)> {
        let mut union = RoaringBitmap::new();
        let mut hints: HashMap<u32, u8> = HashMap::new();
        if prefix.is_empty() || limit == 0 {
            return Ok((union, hints));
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
            return Ok((union, hints));
        };
        if self.has_top_shards {
            let mut stmt = self.conn.prepare_cached(
                "SELECT shard_mask, top_shards FROM attr_shards WHERE norm >= ?1 AND norm < ?2 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![prefix, upper, limit as i64], |r| {
                let bm = decode_shard_mask_col(r.get_ref(0)?)?;
                let top_blob: Vec<u8> = r.get(1).unwrap_or_default();
                Ok((bm, decode_top_shards(&top_blob)))
            })?;
            for r in rows {
                let (bm, top) = r?;
                union |= bm;
                for (sid, pop) in top {
                    hints
                        .entry(sid)
                        .and_modify(|p| {
                            if pop > *p {
                                *p = pop;
                            }
                        })
                        .or_insert(pop);
                }
            }
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT shard_mask FROM attr_shards WHERE norm >= ?1 AND norm < ?2 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![prefix, upper, limit as i64], |r| {
                decode_shard_mask_col(r.get_ref(0)?)
            })?;
            for r in rows {
                union |= r?;
            }
        }
        Ok((union, hints))
    }

    /// Fast B-tree prefix range scan on `attr_shards(norm)` returning the union `RoaringBitmap`
    /// of shard IDs for autocomplete shard routing (`< 0.05 ms`).
    pub fn lookup_prefix_shards(&self, prefix: &str, limit: usize) -> Result<RoaringBitmap> {
        Ok(self.lookup_prefix_shards_with_hints(prefix, limit)?.0)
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

fn encode_top_shards(hints: &[(u32, u8)]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(hints.len() * 5);
    for &(sid, pop) in hints {
        buf.extend_from_slice(&sid.to_le_bytes());
        buf.push(pop);
    }
    buf
}

fn decode_top_shards(bytes: &[u8]) -> Vec<(u32, u8)> {
    let mut out = Vec::with_capacity(bytes.len() / 5);
    for chunk in bytes.chunks_exact(5) {
        let sid = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        out.push((sid, chunk[4]));
    }
    out
}

/// Decode a `shard_mask` column supporting both v2/v3 (`RoaringBitmap` BLOB) and legacy v1 (`i64` bitmask).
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

/// Report returned after enriching a single shard with GeoNames city populations & notable landmarks.
#[derive(Clone, Debug, Default)]
pub struct ShardEnrichStats {
    pub cities_updated: usize,
    pub landmarks_added: usize,
    pub new_attributes: usize,
}

/// Atomically and idempotently enrich an existing shard `core.db` in place:
///   1. Backfill missing Overture city populations (`layer = Locality`) from authoritative GeoNames
///      populated places (updating both `entities.popularity` and `admin_attrs.pop`).
///   2. Append Wikipedia-notable GeoNames landmarks (cathedrals, mosques, temples, capitols, ruins,
///      monuments) falling inside the shard bbox that are not already present (`source_id`).
pub fn enrich_shard_with_geonames(
    core_path: &Path,
    cities: &[GeonamesCity],
    landmarks: &[RawEntity],
) -> Result<ShardEnrichStats> {
    let mut conn = Connection::open(core_path)
        .with_context(|| format!("opening shard for enrichment {}", core_path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -131072;",
    )?;

    let meta = read_meta_map(&conn)?;
    let (min_lat, min_lon, max_lat, max_lon) = match (
        meta.get("min_lat").and_then(|s| s.parse::<f64>().ok()),
        meta.get("min_lon").and_then(|s| s.parse::<f64>().ok()),
        meta.get("max_lat").and_then(|s| s.parse::<f64>().ok()),
        meta.get("max_lon").and_then(|s| s.parse::<f64>().ok()),
    ) {
        (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
        _ => compute_entity_bbox(&conn)?,
    };

    let pad = 0.25;
    // Build fast normalized-name -> local GeoNames cities lookup for this shard's bbox.
    let mut city_by_name: HashMap<&str, Vec<&GeonamesCity>> = HashMap::new();
    for c in cities {
        if c.lat >= min_lat - pad
            && c.lat <= max_lat + pad
            && c.lon >= min_lon - pad
            && c.lon <= max_lon + pad
        {
            for nm in &c.norm_names {
                city_by_name.entry(nm.as_str()).or_default().push(c);
            }
        }
    }

    // Filter candidate landmarks inside this shard's bbox.
    let local_landmarks: Vec<&RawEntity> = landmarks
        .iter()
        .filter(|e| e.lat >= min_lat && e.lat <= max_lat && e.lon >= min_lon && e.lon <= max_lon)
        .collect();

    let mut stats = ShardEnrichStats::default();
    let tx = conn.transaction()?;

    // ------------------------------------------------------------------
    // Pass 1: Backfill missing Locality populations in `entities` & `admin_attrs`,
    //         fix any Landmark-overwritten `admin_attrs` layer (e.g. `Manchester`, `Toronto`),
    //         and collect major GeoNames cities (>= 100k pop) absent from Overture (e.g. `Jerusalem`).
    // ------------------------------------------------------------------
    let mut missing_major_cities: Vec<RawEntity> = Vec::new();
    if !city_by_name.is_empty() {
        let localities: Vec<(i64, String, f64, f64, f64)> = {
            let mut stmt = tx.prepare(
                "SELECT entity_id, name, lat, lon, popularity FROM entities WHERE layer = 3",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                ))
            })?;
            let mut v = Vec::new();
            for r in rows {
                v.push(r?);
            }
            v
        };

        let mut upd_ent =
            tx.prepare("UPDATE entities SET popularity = ?1 WHERE entity_id = ?2")?;
        // Ensure a matched Locality (layer = 3) always reclaims `layer = 3` in `admin_attrs`
        // if a Landmark/POI (`layer > 3`, e.g. Manchester Airport / Toronto Islands) previously
        // occupied the slot with a higher raw popularity!
        let mut upsert_admin = tx.prepare(
            "INSERT INTO admin_attrs (norm, layer, pop) VALUES (?1, 3, ?2)
             ON CONFLICT(norm) DO UPDATE SET
               layer = CASE WHEN admin_attrs.layer > 3 THEN 3 ELSE admin_attrs.layer END,
               pop   = CASE WHEN admin_attrs.layer > 3 THEN excluded.pop ELSE MAX(admin_attrs.pop, excluded.pop) END",
        )?;
        let mut upd_existing_admin = tx.prepare(
            "UPDATE admin_attrs
             SET layer = CASE WHEN layer > 3 THEN 3 ELSE layer END,
                 pop   = CASE WHEN layer > 3 THEN ?1 ELSE MAX(pop, ?1) END
             WHERE norm = ?2",
        )?;

        let mut matched_gn_city_ids: HashSet<&str> = HashSet::new();

        for (eid, name, lat, lon, cur_pop) in &localities {
            let norm = normalize_attribute(name);
            // Also expose bare 2+ char CJK city stems (`台北市` -> `台北`, `東京都` -> `東京`,
            // `北京市` -> `北京`, `上海市` -> `上海`) as alias attributes on existing shards!
            if texspace_text::contains_cjk(&norm) && norm.chars().count() >= 3 {
                if let Some(stem) = norm
                    .strip_suffix('市')
                    .or_else(|| norm.strip_suffix('都'))
                    .or_else(|| norm.strip_suffix('府'))
                {
                    if stem.chars().count() >= 2 {
                        missing_major_cities.push(RawEntity {
                            source: Source::Overture,
                            layer: Layer::Locality,
                            source_id: format!("cjk:stem:{eid}"),
                            name: name.clone(),
                            shortcode: String::new(),
                            lat: *lat,
                            lon: *lon,
                            popularity: (*cur_pop).max(0.75),
                            attributes: vec![stem.to_string()],
                            parents: Vec::new(),
                            geometry: Geometry::Point(Point::new(*lon, *lat)),
                            point_radius_m: 14_000.0,
                        });
                    }
                }
            }
            let Some(cands) = city_by_name.get(norm.as_str()) else {
                continue;
            };
            // Pick the highest-prominence GeoNames city sharing this normalized name within 25 km.
            let mut best_pop = 0.0f64;
            let mut best_city: Option<&GeonamesCity> = None;
            let mut best_has_wiki = false;
            for &c in cands {
                if haversine_meters(*lat, *lon, c.lat, c.lon) <= 25_000.0 {
                    matched_gn_city_ids.insert(c.gn_id.as_str());
                    let cap_bonus = if c.is_national_capital {
                        0.04
                    } else if c.is_admin1_capital {
                        0.02
                    } else {
                        0.0
                    };
                    let pop_score =
                        (((c.population as f64) + 1.0).ln() / 17.5).clamp(0.40, 0.94);
                    let fused = if c.wiki_links > 0 {
                        let wiki_score = (0.28 + ((c.wiki_links as f64) + 1.0).ln() * 0.145)
                            .clamp(0.32, 0.96);
                        0.48 * pop_score + 0.52 * wiki_score
                    } else {
                        pop_score
                    };
                    let p = (fused + cap_bonus).clamp(0.45, 0.98);
                    if best_city.is_none() || p > best_pop {
                        best_pop = p;
                        best_city = Some(c);
                        best_has_wiki = c.wiki_links > 0;
                    }
                }
            }
            if let Some(c) = best_city {
                let target_pop = if best_has_wiki {
                    best_pop
                } else {
                    best_pop.max(*cur_pop)
                };
                if (target_pop - *cur_pop).abs() > 0.01 {
                    upd_ent.execute(params![target_pop, eid])?;
                    stats.cities_updated += 1;
                }
                if norm.chars().count() >= 2 {
                    if best_has_wiki {
                        tx.execute(
                            "INSERT INTO admin_attrs (norm, layer, pop) VALUES (?1, 3, ?2)
                             ON CONFLICT(norm) DO UPDATE SET
                               layer = CASE WHEN admin_attrs.layer > 3 THEN 3 ELSE admin_attrs.layer END,
                               pop   = CASE WHEN admin_attrs.layer >= 3 THEN excluded.pop ELSE MAX(admin_attrs.pop, excluded.pop) END",
                            params![norm, target_pop],
                        )?;
                    } else {
                        upsert_admin.execute(params![norm, target_pop])?;
                    }
                }
                for an in &c.norm_names {
                    if an.chars().count() >= 2 && an != &norm {
                        if best_has_wiki {
                            tx.execute(
                                "UPDATE admin_attrs
                                 SET layer = CASE WHEN layer > 3 THEN 3 ELSE layer END,
                                     pop   = CASE WHEN layer >= 3 THEN ?1 ELSE MAX(pop, ?1) END
                                 WHERE norm = ?2",
                                params![target_pop, an],
                            )?;
                        } else {
                            upd_existing_admin.execute(params![target_pop, an])?;
                        }
                    }
                }
            }
        }

        // Synthesize any major world city (>= 100k pop) inside this shard bbox that was absent
        // from Overture Divisions (e.g. `Jerusalem` 936k!).
        for c in cities {
            if c.population < 100_000 {
                continue;
            }
            if c.lat < min_lat || c.lat > max_lat || c.lon < min_lon || c.lon > max_lon {
                continue;
            }
            if matched_gn_city_ids.contains(c.gn_id.as_str()) {
                continue;
            }
            // Check if any existing Locality entity already sits within 15 km with the same primary_norm.
            let already_present = localities.iter().any(|(_, nm, la, lo, _)| {
                haversine_meters(*la, *lo, c.lat, c.lon) <= 15_000.0
                    && normalize_attribute(nm) == c.primary_norm
            });
            if already_present {
                continue;
            }
            let cap_bonus = if c.is_national_capital {
                0.04
            } else if c.is_admin1_capital {
                0.02
            } else {
                0.0
            };
            let pop_score = (((c.population as f64) + 1.0).ln() / 17.5).clamp(0.45, 0.94);
            let fused = if c.wiki_links > 0 {
                let wiki_score =
                    (0.28 + ((c.wiki_links as f64) + 1.0).ln() * 0.145).clamp(0.32, 0.96);
                0.48 * pop_score + 0.52 * wiki_score
            } else {
                pop_score
            };
            let pop = (fused + cap_bonus).clamp(0.55, 0.98);
            let radius_m = if c.population >= 1_000_000 {
                18_000.0
            } else if c.population >= 250_000 {
                12_000.0
            } else {
                7_500.0
            };
            missing_major_cities.push(RawEntity {
                source: Source::Geonames,
                layer: Layer::Locality,
                source_id: format!("gn:city:{}", c.gn_id),
                name: c.name.clone(),
                shortcode: String::new(),
                lat: c.lat,
                lon: c.lon,
                popularity: pop,
                attributes: c.norm_names.clone(),
                parents: Vec::new(),
                geometry: Geometry::Point(Point::new(c.lon, c.lat)),
                point_radius_m: radius_m,
            });
        }
    }

    // ------------------------------------------------------------------
    // Pass 2: Idempotently inject new notable landmarks/cities AND merge new multilingual
    //         aliases & upgraded Wikipedia popularity onto existing `gn:*` / `ov:*` entities!
    // ------------------------------------------------------------------
    if !local_landmarks.is_empty() || !missing_major_cities.is_empty() {
        let mut existing_by_sid: HashMap<String, (i64, f64)> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT source_id, entity_id, popularity FROM entities WHERE source IN (3, 5)",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })?;
            for r in rows {
                let (sid, eid, pop) = r?;
                existing_by_sid.insert(sid, (eid, pop));
            }
        }

        let all_candidates: Vec<&RawEntity> = local_landmarks
            .into_iter()
            .chain(missing_major_cities.iter())
            .collect();

        type ExistingAdminRow = (i64, u8, f64, f64, f64);
        let mut existing_admins_by_norm: HashMap<String, Vec<ExistingAdminRow>> = HashMap::new();
        let has_wd = all_candidates.iter().any(|e| e.source_id.starts_with("wd:"));
        if has_wd {
            let mut stmt = tx.prepare(
                "SELECT entity_id, name, layer, lat, lon, popularity FROM entities WHERE layer IN (0, 1, 2, 3, 4, 5, 6) AND source != 3",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as u8,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, f64>(5)?,
                ))
            })?;
            for r in rows {
                let (eid, name, layer, lat, lon, pop) = r?;
                let norm = normalize_attribute(&name);
                if !norm.is_empty() {
                    existing_admins_by_norm
                        .entry(norm)
                        .or_default()
                        .push((eid, layer, lat, lon, pop));
                }
            }
        }

        if !all_candidates.is_empty() {
            let mut next_eid: i64 = tx
                .query_row("SELECT COALESCE(MAX(entity_id), 0) FROM entities", [], |r| {
                    r.get::<_, i64>(0)
                })?
                + 1;
            let mut next_aid: u32 = tx
                .query_row("SELECT COALESCE(MAX(attr_id), 0) FROM attributes", [], |r| {
                    r.get::<_, i64>(0)
                })? as u32
                + 1;
            let total_entities_f = (next_eid as f64 + all_candidates.len() as f64).max(1.0);

            // Cache existing attributes touched by the new/enriched landmarks.
            let mut attr_cache: HashMap<String, (u32, i64, S2Footprint, bool)> = HashMap::new();
            let mut new_attr_trigrams: HashMap<u32, Vec<u32>> = HashMap::new();

            {
                let mut find_attr = tx.prepare(
                    "SELECT attr_id, entity_count, footprint FROM attributes WHERE norm = ?1",
                )?;
                let mut ins_ent = tx.prepare(
                    "INSERT INTO entities (entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                let mut upd_ent_pop =
                    tx.prepare("UPDATE entities SET popularity = ?1 WHERE entity_id = ?2")?;
                let mut has_cell = tx.prepare(
                    "SELECT 1 FROM attr_entity_cells WHERE attr_id = ?1 AND cell_id = ?2 AND entity_id = ?3 LIMIT 1",
                )?;
                let mut ins_cell = tx.prepare(
                    "INSERT OR IGNORE INTO attr_entity_cells (attr_id, cell_id, entity_id)
                     VALUES (?1, ?2, ?3)",
                )?;
                let mut upsert_admin = tx.prepare(
                    "INSERT INTO admin_attrs (norm, layer, pop) VALUES (?1, ?2, ?3)
                     ON CONFLICT(norm) DO UPDATE SET
                       layer = CASE WHEN excluded.layer = 3 AND admin_attrs.layer > 3 THEN 3 ELSE admin_attrs.layer END,
                       pop   = CASE WHEN excluded.layer = 3 AND admin_attrs.layer > 3 THEN excluded.pop ELSE MAX(admin_attrs.pop, excluded.pop) END",
                )?;
                let mut synced_admin_pop: HashMap<i64, f64> = HashMap::new();

                for ent in &all_candidates {
                    // For Wikidata Locality/Neighbourhood records (or any Wikidata city-state like
                    // Berlin/Singapore/Hong Kong/Monaco whose primary name matches an existing
                    // Country/Region/Locality within 15 km), merge upgraded sitelink prominence
                    // and multilingual aliases onto the existing admin entity instead of creating
                    // a duplicate admin/landmark row!
                    let matched_existing_admin = if ent.source_id.starts_with("wd:") {
                        let is_wd_admin =
                            matches!(ent.layer, Layer::Locality | Layer::Neighbourhood);
                        let primary_norm = normalize_attribute(&ent.name);
                        let mut best: Option<(i64, f64, f64)> = None; // (eid, pop, sort_key)
                        if is_wd_admin {
                            let want_locality = ent.layer == Layer::Locality;
                            for an in &ent.attributes {
                                if let Some(cands) = existing_admins_by_norm.get(an) {
                                    for &(aeid, alayer, ala, alo, apop) in cands {
                                        let layer_ok = if want_locality {
                                            alayer == 3
                                        } else {
                                            (4..=6).contains(&alayer)
                                        };
                                        if !layer_ok {
                                            continue;
                                        }
                                        let dist = haversine_meters(ent.lat, ent.lon, ala, alo);
                                        if dist <= 15_000.0 {
                                            let key = apop * 10.0 - dist / 15_000.0;
                                            if best.is_none_or(|b| key > b.2) {
                                                best = Some((aeid, apop, key));
                                            }
                                        }
                                    }
                                }
                            }
                            // If a Wikidata municipality/district (e.g. `Eixample`, `Shibuya`) is
                            // modeled as a Macrohood/Neighbourhood polygon in Overture divisions,
                            // merge onto that exact-name polygon within 5 km rather than creating a
                            // duplicate point-only Locality!
                            if best.is_none() && want_locality {
                                if let Some(cands) = existing_admins_by_norm.get(&primary_norm) {
                                    for &(aeid, alayer, ala, alo, apop) in cands {
                                        if (4..=6).contains(&alayer) {
                                            let dist = haversine_meters(ent.lat, ent.lon, ala, alo);
                                            if dist <= 5_000.0 {
                                                let key = apop * 10.0 - dist / 5_000.0;
                                                if best.is_none_or(|b| key > b.2) {
                                                    best = Some((aeid, apop, key));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(cands) = existing_admins_by_norm.get(&primary_norm) {
                            for &(aeid, alayer, ala, alo, apop) in cands {
                                if alayer <= 3 {
                                    let dist = haversine_meters(ent.lat, ent.lon, ala, alo);
                                    if dist <= 20_000.0 {
                                        let key = apop * 10.0 - dist / 20_000.0;
                                        if best.is_none_or(|b| key > b.2) {
                                            best = Some((aeid, apop, key));
                                        }
                                    }
                                }
                            }
                        }
                        best.map(|(aeid, apop, _)| (aeid, apop))
                    } else {
                        None
                    };

                    let (eid, is_existing) = if let Some((existing_eid, existing_pop)) =
                        matched_existing_admin
                    {
                        let target_pop = synced_admin_pop
                            .get(&existing_eid)
                            .copied()
                            .map_or(ent.popularity, |prev| prev.max(ent.popularity));
                        synced_admin_pop.insert(existing_eid, target_pop);
                        if (target_pop - existing_pop).abs() > 0.01 {
                            upd_ent_pop.execute(params![target_pop, existing_eid])?;
                            stats.cities_updated += 1;
                        }
                        (existing_eid, true)
                    } else {
                        match existing_by_sid.get(&ent.source_id) {
                            Some(&(existing_eid, existing_pop)) => {
                                if (ent.popularity - existing_pop).abs() > 0.01 {
                                    upd_ent_pop.execute(params![ent.popularity, existing_eid])?;
                                }
                                (existing_eid, true)
                            }
                            None => {
                                // Only synthesize missing Wikidata Locality rows when notable (>=0.72).
                                if ent.source_id.starts_with("wd:")
                                    && ent.layer == Layer::Locality
                                    && ent.popularity < 0.72
                                {
                                    continue;
                                }
                                let new_eid = next_eid;
                                next_eid += 1;
                                let wkb = encode_wkb(&ent.geometry);
                                let empty_parents: &[u8] = &[];
                                ins_ent.execute(params![
                                    new_eid,
                                    ent.source as u8 as i64,
                                    ent.layer as u8 as i64,
                                    &ent.source_id,
                                    &ent.name,
                                    ent.lat,
                                    ent.lon,
                                    ent.popularity,
                                    empty_parents,
                                    wkb,
                                ])?;
                                existing_by_sid
                                    .insert(ent.source_id.clone(), (new_eid, ent.popularity));
                                stats.landmarks_added += 1;
                                (new_eid, false)
                            }
                        }
                    };

                    let fp = cover_point(ent.lat, ent.lon, ent.point_radius_m, 8);
                    for attr_norm in &ent.attributes {
                        if attr_norm.is_empty() {
                            continue;
                        }
                        if !attr_cache.contains_key(attr_norm) {
                            if let Ok((aid, ecnt, fp_blob)) =
                                find_attr.query_row(params![attr_norm], |r| {
                                    Ok((
                                        r.get::<_, i64>(0)? as u32,
                                        r.get::<_, i64>(1)?,
                                        r.get::<_, Vec<u8>>(2)?,
                                    ))
                                })
                            {
                                let existing_fp = S2Footprint::from_bytes(&fp_blob)
                                    .unwrap_or_else(|_| S2Footprint::empty());
                                attr_cache
                                    .insert(attr_norm.clone(), (aid, ecnt, existing_fp, false));
                            } else {
                                let aid = next_aid;
                                next_aid += 1;
                                stats.new_attributes += 1;
                                for g in extract_trigrams(attr_norm) {
                                    new_attr_trigrams.entry(g).or_default().push(aid);
                                }
                                attr_cache.insert(
                                    attr_norm.clone(),
                                    (aid, 0, S2Footprint::empty(), true),
                                );
                            }
                        }

                        let (aid, ecnt, agg_fp, is_new_attr) =
                            attr_cache.get_mut(attr_norm).expect("attr cached");
                        let aid_i64 = *aid as i64;
                        let first_cell_i64 = fp.cells().first().copied().map(cell_to_sqlite_i64);
                        let already_linked = is_existing
                            && !*is_new_attr
                            && first_cell_i64.is_some_and(|fc| {
                                has_cell.exists(params![aid_i64, fc, eid]).unwrap_or(false)
                            });
                        if !already_linked {
                            *ecnt += 1;
                            *agg_fp = agg_fp.union(&fp);
                            agg_fp.coarsen_to_max_cells(512);
                            for &c in fp.cells() {
                                ins_cell.execute(params![aid_i64, cell_to_sqlite_i64(c), eid])?;
                            }
                        }
                        let is_routable_airport = ent.layer == Layer::Campus
                            && (ent.source == Source::Geonames
                                || (ent.source == Source::Overture && ent.popularity >= 0.50))
                            && {
                                let low = ent.name.to_ascii_lowercase();
                                low.contains("airport")
                                    || low.contains("aeroport")
                                    || low.contains("aeropuerto")
                                    || low.contains("aeroporto")
                                    || low.contains("flughafen")
                                    || low.contains("air center")
                                    || low.contains("airfield")
                            };
                        if ent.layer != Layer::Venue
                            && (ent.layer == Layer::Locality
                                || ent.popularity >= 0.65
                                || is_routable_airport)
                            && attr_norm.chars().count() >= 2
                        {
                            upsert_admin.execute(params![
                                attr_norm,
                                ent.layer as u8 as i64,
                                ent.popularity
                            ])?;
                        }
                    }
                }
            }

            // Flush new & updated attributes.
            {
                let mut ins_attr = tx.prepare(
                    "INSERT INTO attributes (attr_id, norm, idf, entity_count, cell_count, footprint)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                let mut upd_attr = tx.prepare(
                    "UPDATE attributes SET idf = ?1, entity_count = ?2, cell_count = ?3, footprint = ?4
                     WHERE attr_id = ?5",
                )?;
                for (norm, (aid, ecnt, fp, is_new)) in attr_cache {
                    let idf = (total_entities_f / (ecnt.max(1) as f64)).ln().max(0.5);
                    let fp_bytes = fp.to_bytes();
                    let cell_cnt = fp.cells().len() as i64;
                    if is_new {
                        ins_attr.execute(params![
                            aid as i64,
                            norm,
                            idf,
                            ecnt,
                            cell_cnt,
                            fp_bytes
                        ])?;
                    } else {
                        upd_attr.execute(params![idf, ecnt, cell_cnt, fp_bytes, aid as i64])?;
                    }
                }
            }

            // Update RoaringBitmap trigram postings for newly created attributes.
            if !new_attr_trigrams.is_empty() {
                let mut get_tg =
                    tx.prepare("SELECT postings FROM trigram_postings WHERE gram = ?1")?;
                let mut put_tg = tx.prepare(
                    "INSERT INTO trigram_postings (gram, postings) VALUES (?1, ?2)
                     ON CONFLICT(gram) DO UPDATE SET postings = excluded.postings",
                )?;
                for (gram, new_ids) in new_attr_trigrams {
                    let mut bm = match get_tg
                        .query_row(params![gram as i64], |r| r.get::<_, Vec<u8>>(0))
                    {
                        Ok(blob) => decode_roaring(&blob).unwrap_or_default(),
                        Err(_) => RoaringBitmap::new(),
                    };
                    for aid in new_ids {
                        bm.insert(aid);
                    }
                    put_tg.execute(params![gram as i64, encode_roaring(&bm)])?;
                }
            }

            // Update shard meta counts.
            let total_ents: i64 =
                tx.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0))?;
            let total_attrs: i64 =
                tx.query_row("SELECT COUNT(*) FROM attributes", [], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO meta (key, val) VALUES ('entities', ?1)
                 ON CONFLICT(key) DO UPDATE SET val = excluded.val",
                params![total_ents.to_string()],
            )?;
            tx.execute(
                "INSERT INTO meta (key, val) VALUES ('attributes', ?1)
                 ON CONFLICT(key) DO UPDATE SET val = excluded.val",
                params![total_attrs.to_string()],
            )?;
        }
    }

    tx.commit()?;
    conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
    Ok(stats)
}

/// Remove legacy raw GeoNames entities (`source = 3 AND source_id LIKE 'gn:%'`) in-place
/// while keeping all Wikidata (`wd:%`), Overture (`ov*`), and OpenAddresses (`oa:*`) rows intact.
pub fn prune_geonames_from_shard(core_path: &Path) -> Result<(usize, usize)> {
    prune_source_prefix_from_shard(core_path, "gn:%", true)
}

/// Remove previously-ingested Wikidata entities (`source = 3 AND source_id LIKE 'wd:%'`) in-place
/// (plus any orphaned attributes and stale `admin_attrs` entries) for clean idempotent refreshes.
pub fn prune_wikidata_from_shard(core_path: &Path) -> Result<(usize, usize)> {
    prune_source_prefix_from_shard(core_path, "wd:%", false)
}

fn prune_source_prefix_from_shard(
    core_path: &Path,
    source_id_like: &str,
    vacuum: bool,
) -> Result<(usize, usize)> {
    let mut conn = Connection::open(core_path)
        .with_context(|| format!("opening shard for source prune {}", core_path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -131072;",
    )?;

    let tx = conn.transaction()?;
    tx.execute_batch("CREATE TEMP TABLE _del_gn(entity_id INTEGER PRIMARY KEY);")?;
    tx.execute(
        "INSERT INTO _del_gn
         SELECT entity_id FROM entities WHERE source = 3 AND source_id LIKE ?1",
        params![source_id_like],
    )?;
    let del_ents: usize =
        tx.query_row("SELECT COUNT(*) FROM _del_gn", [], |r| r.get::<_, i64>(0))? as usize;
    if del_ents == 0 {
        tx.commit()?;
        conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
        return Ok((0, 0));
    }

    // Collect every attr_id linked to a pruned GeoNames entity in a single scan.
    let touched_aids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT aec.attr_id
             FROM attr_entity_cells aec
             JOIN _del_gn d ON d.entity_id = aec.entity_id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut v = Vec::new();
        for r in rows {
            v.push(r?);
        }
        v
    };

    tx.execute_batch(
        "DELETE FROM attr_entity_cells
         WHERE entity_id IN (SELECT entity_id FROM _del_gn);
         DELETE FROM entities
         WHERE entity_id IN (SELECT entity_id FROM _del_gn);",
    )?;

    let total_ents: i64 = tx.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0))?;
    let total_ents_f = (total_ents.max(1)) as f64;

    let mut del_aids: Vec<(u32, String)> = Vec::new();
    {
        let mut cnt_stmt = tx.prepare(
            "SELECT COUNT(DISTINCT entity_id) FROM attr_entity_cells WHERE attr_id = ?1",
        )?;
        let mut get_norm = tx.prepare("SELECT norm FROM attributes WHERE attr_id = ?1")?;
        let mut upd_attr =
            tx.prepare("UPDATE attributes SET entity_count = ?1, idf = ?2 WHERE attr_id = ?3")?;
        let mut del_attr = tx.prepare("DELETE FROM attributes WHERE attr_id = ?1")?;
        let mut del_admin = tx.prepare("DELETE FROM admin_attrs WHERE norm = ?1")?;
        let mut admin_rem_stmt = tx.prepare(
            "SELECT MIN(e.layer), MAX(e.popularity)
             FROM attr_entity_cells aec
             JOIN entities e ON e.entity_id = aec.entity_id
             WHERE aec.attr_id = ?1 AND e.layer <= 6",
        )?;
        let mut upd_admin =
            tx.prepare("UPDATE admin_attrs SET layer = ?1, pop = ?2 WHERE norm = ?3")?;

        for aid in touched_aids {
            let rem: i64 = cnt_stmt.query_row(params![aid], |r| r.get(0))?;
            if rem == 0 {
                if let Ok(norm) = get_norm.query_row(params![aid], |r| r.get::<_, String>(0)) {
                    del_attr.execute(params![aid])?;
                    del_admin.execute(params![&norm])?;
                    del_aids.push((aid as u32, norm));
                }
            } else {
                let idf = (total_ents_f / (rem as f64)).ln().max(0.5);
                upd_attr.execute(params![rem, idf, aid])?;
                if let Ok(norm) = get_norm.query_row(params![aid], |r| r.get::<_, String>(0)) {
                    let admin_rem: (Option<i64>, Option<f64>) = admin_rem_stmt
                        .query_row(params![aid], |r| Ok((r.get(0)?, r.get(1)?)))
                        .unwrap_or((None, None));
                    match admin_rem {
                        (Some(min_layer), Some(max_pop)) => {
                            upd_admin.execute(params![min_layer, max_pop, &norm])?;
                        }
                        _ => {
                            del_admin.execute(params![&norm])?;
                        }
                    }
                }
            }
        }
    }

    // Remove deleted orphan attr_ids from trigram RoaringBitmaps.
    if !del_aids.is_empty() {
        let mut by_gram: HashMap<u32, Vec<u32>> = HashMap::new();
        for (aid, norm) in &del_aids {
            for g in extract_trigrams(norm) {
                by_gram.entry(g).or_default().push(*aid);
            }
        }
        let mut get_tg = tx.prepare("SELECT postings FROM trigram_postings WHERE gram = ?1")?;
        let mut put_tg = tx.prepare("UPDATE trigram_postings SET postings = ?1 WHERE gram = ?2")?;
        let mut del_tg = tx.prepare("DELETE FROM trigram_postings WHERE gram = ?1")?;
        for (gram, aids) in by_gram {
            if let Ok(blob) = get_tg.query_row(params![gram as i64], |r| r.get::<_, Vec<u8>>(0)) {
                if let Ok(mut bm) = decode_roaring(&blob) {
                    for aid in aids {
                        bm.remove(aid);
                    }
                    if bm.is_empty() {
                        del_tg.execute(params![gram as i64])?;
                    } else {
                        put_tg.execute(params![encode_roaring(&bm), gram as i64])?;
                    }
                }
            }
        }
    }

    let total_attrs: i64 = tx.query_row("SELECT COUNT(*) FROM attributes", [], |r| r.get(0))?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, val) VALUES ('entities', ?1)",
        params![total_ents.to_string()],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO meta(key, val) VALUES ('attributes', ?1)",
        params![total_attrs.to_string()],
    )?;
    let del_attrs = del_aids.len();
    tx.commit()?;
    if vacuum {
        conn.execute_batch("PRAGMA journal_mode = DELETE; VACUUM;")?;
    } else {
        conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
    }
    Ok((del_ents, del_attrs))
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

        // Top-shards prominence roundtrip
        let hints = vec![(142u32, 240u8), (7u32, 130u8), (311u32, 90u8)];
        let enc = encode_top_shards(&hints);
        assert_eq!(decode_top_shards(&enc), hints);
    }
}
