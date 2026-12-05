//! SQLite-to-TXG v1 converter (`core.db` + optional `parcels.db` -> `<shard>.txg` + `router.txg`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use texspace_spatial::{Footprint, S2Footprint, sqlite_i64_to_cell, wkb};
use texspace_text::normalize_attribute;
use texspace_txg::{
    AttrShardRow, Compression, HEADER_SIZE, RouterAdminRow, RouterWriteStats, ShardCatalogEntry,
    ShardHeader, ShardInputAddr, ShardInputAttr, ShardInputEntity, ShardSet, ShardWriteStats,
    write_router_txg, write_router_txg_v3, write_shard_txg, write_shard_txg_v3,
};

#[derive(Clone, Copy, Debug)]
pub struct TxgPackOptions {
    /// Archive format version (`2` = TXG v2, `3` = TXG v3 with SoA columnar blocks, bucketed POST
    /// pages, contiguous `ADMIN_NAMES`, Hilbert `RGEO` tiles, and boot-resident router tables).
    pub format_version: u8,
    /// Block compression codec (`Deflate` for CDN/browser, `Lz4` for local NVMe `mmap`).
    pub compression: Compression,
}

impl Default for TxgPackOptions {
    fn default() -> Self {
        Self {
            format_version: 2,
            compression: Compression::Deflate,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TxgShardExportResult {
    pub shard_id: String,
    pub rel_path: String,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub stats: ShardWriteStats,
    pub attr_norms: Vec<String>,
    pub router_admins: Vec<RouterAdminRow>,
    pub elapsed_secs: f64,
}

#[derive(Clone, Debug)]
pub struct TxgPackReport {
    pub shards: Vec<TxgShardExportResult>,
    pub router: Option<RouterWriteStats>,
    pub total_bytes: u64,
    pub elapsed_secs: f64,
}

/// Read authoritative shard bounding box from `core.db`'s `meta` table (matching `router.db`),
/// falling back to local-level entities (`layer >= 5`, excluding macro country/region centroids that
/// sit far outside the shard such as `"United States"` in Kansas inside `us_ct`).
fn read_shard_bbox(conn: &Connection, entities: &[ShardInputEntity]) -> (f64, f64, f64, f64) {
    let mut meta: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT key, val FROM meta") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for row in rows.flatten() {
                meta.insert(row.0, row.1);
            }
        }
    }
    if let (Some(a), Some(b), Some(c), Some(d)) = (
        meta.get("min_lat").and_then(|s| s.parse::<f64>().ok()),
        meta.get("min_lon").and_then(|s| s.parse::<f64>().ok()),
        meta.get("max_lat").and_then(|s| s.parse::<f64>().ok()),
        meta.get("max_lon").and_then(|s| s.parse::<f64>().ok()),
    ) {
        if a <= c && b <= d {
            return (a, b, c, d);
        }
    }
    let (mut min_lat, mut max_lat) = (90.0_f64, -90.0_f64);
    let (mut min_lon, mut max_lon) = (180.0_f64, -180.0_f64);
    for e in entities {
        if e.layer >= 5 && e.lat.is_finite() && e.lon.is_finite() {
            min_lat = min_lat.min(e.lat);
            max_lat = max_lat.max(e.lat);
            min_lon = min_lon.min(e.lon);
            max_lon = max_lon.max(e.lon);
        }
    }
    if min_lat > max_lat {
        for e in entities {
            if e.lat.is_finite() && e.lon.is_finite() {
                min_lat = min_lat.min(e.lat);
                max_lat = max_lat.max(e.lat);
                min_lon = min_lon.min(e.lon);
                max_lon = max_lon.max(e.lon);
            }
        }
    }
    if min_lat > max_lat {
        (0.0, 0.0, 0.0, 0.0)
    } else {
        (min_lat, min_lon, max_lat, max_lon)
    }
}

/// Enrich per-shard `router_admins` with exonyms, dual-script aliases, and state/region abbreviations
/// from `core.db`'s `admin_attrs` table (mirroring `router.db` v3 prominence hints).
fn enrich_router_admins_from_admin_attrs(
    conn: &Connection,
    shard_idx: u16,
    center_lat: f64,
    center_lon: f64,
    existing: Vec<RouterAdminRow>,
) -> Result<Vec<RouterAdminRow>> {
    let mut best: HashMap<String, RouterAdminRow> = HashMap::with_capacity(existing.len());
    for row in existing {
        best.entry(row.name_norm.clone())
            .and_modify(|cur| {
                if row.pop_q8 > cur.pop_q8 || (row.pop_q8 == cur.pop_q8 && row.layer < cur.layer) {
                    *cur = row.clone();
                }
            })
            .or_insert(row);
    }

    let has_admin_attrs = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='admin_attrs'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if !has_admin_attrs {
        return Ok(best.into_values().collect());
    }

    let mut pending: Vec<(String, u8, f64, u8)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT norm, layer, pop FROM admin_attrs
             WHERE (layer IN (0, 1, 2, 3) AND pop >= 0.48)
                OR (layer = 10 AND pop >= 0.65)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u8,
                r.get::<_, f64>(2)?,
            ))
        })?;
        for r in rows {
            let (norm, layer, pop) = r?;
            if norm.len() < 2 {
                continue;
            }
            let pop_q8 = (pop.clamp(0.0, 1.0) * 255.0).round() as u8;
            let skip = best.get(&norm).is_some_and(|cur| {
                cur.pop_q8 > pop_q8 || (cur.pop_q8 == pop_q8 && cur.layer <= layer)
            });
            if !skip {
                pending.push((norm, layer, pop, pop_q8));
            }
        }
    }

    if !pending.is_empty() {
        let mut lookup = conn.prepare(
            "SELECT e.name, e.lat, e.lon
             FROM attributes a
             JOIN attr_entity_cells c ON c.attr_id = a.attr_id
             JOIN entities e ON e.entity_id = c.entity_id
             WHERE a.norm = ?1 AND e.layer = ?2 AND e.popularity >= ?3
             LIMIT 1",
        )?;
        for (norm, layer, pop, pop_q8) in pending {
            let (disp, lat, lon) = lookup
                .query_row(rusqlite::params![&norm, layer as i64, pop - 0.05], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))
                })
                .unwrap_or_else(|_| (norm.clone(), center_lat, center_lon));
            let row = RouterAdminRow {
                name_norm: norm.clone(),
                display_name: disp,
                layer,
                pop_q8,
                shard_idx,
                lat,
                lon,
            };
            best.entry(norm)
                .and_modify(|cur| {
                    if row.pop_q8 > cur.pop_q8 || (row.pop_q8 == cur.pop_q8 && row.layer < cur.layer) {
                        *cur = row.clone();
                    }
                })
                .or_insert(row);
        }
    }

    Ok(best.into_values().collect())
}

/// Convert one SQLite shard (`core.db` + optional sibling `parcels.db`) into `<out_txg>` (TXG v2 Deflate).
pub fn export_sqlite_shard_to_txg(
    shard_id: &str,
    core_path: &Path,
    parcels_path: Option<&Path>,
    out_txg: &Path,
    rel_path: &str,
    shard_idx_for_router: u16,
) -> Result<TxgShardExportResult> {
    export_sqlite_shard_to_txg_with_opts(
        shard_id,
        core_path,
        parcels_path,
        out_txg,
        rel_path,
        shard_idx_for_router,
        TxgPackOptions::default(),
    )
}

/// Convert one SQLite shard (`core.db` + optional sibling `parcels.db`) into `<out_txg>` with explicit TXG format version & codec.
pub fn export_sqlite_shard_to_txg_with_opts(
    shard_id: &str,
    core_path: &Path,
    parcels_path: Option<&Path>,
    out_txg: &Path,
    rel_path: &str,
    shard_idx_for_router: u16,
    opts: TxgPackOptions,
) -> Result<TxgShardExportResult> {
    let t0 = Instant::now();
    let conn = Connection::open_with_flags(core_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", core_path.display()))?;
    let _ = conn.execute_batch("PRAGMA mmap_size = 2147483648; PRAGMA temp_store = MEMORY;");

    // 1. Load all entities.
    let mut entities: Vec<ShardInputEntity> = Vec::new();
    let mut router_admins: Vec<RouterAdminRow> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT entity_id, source, layer, name, lat, lon, popularity, geom_wkb FROM entities",
        )?;
        let rows = stmt.query_map([], |r| {
            let eid: i64 = r.get(0)?;
            let src: i64 = r.get(1)?;
            let lyr: i64 = r.get(2)?;
            let name: String = r.get(3)?;
            let lat: f64 = r.get(4)?;
            let lon: f64 = r.get(5)?;
            let pop: f64 = r.get(6)?;
            let wkb_bytes: Vec<u8> = r.get(7)?;
            Ok((eid, src as u8, lyr as u8, name, lat, lon, pop, wkb_bytes))
        })?;
        for row in rows {
            let (eid, source, layer, name, lat, lon, popularity, wkb_bytes) = row?;
            let geometry = if wkb_bytes.is_empty() {
                None
            } else {
                wkb::decode_wkb(&wkb_bytes).ok()
            };
            // Collect notable global admin places / landmarks for `router.txg` zero-shard autocomplete.
            // Tighten `layer == 10` (Landmark) to `>= 0.72` so 8.9M minor POIs don't bloat `RouterRoot`!
            if (matches!(layer, 0..=3 | 5 | 6) && popularity >= 0.48)
                || (layer == 10 && popularity >= 0.72)
            {
                let norm = normalize_attribute(&name);
                if norm.len() >= 2 {
                    router_admins.push(RouterAdminRow {
                        name_norm: norm,
                        display_name: name.clone(),
                        layer,
                        pop_q8: (popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                        shard_idx: shard_idx_for_router,
                        lat,
                        lon,
                    });
                }
            }
            entities.push(ShardInputEntity {
                orig_entity_id: eid,
                layer,
                source,
                popularity,
                lat,
                lon,
                name,
                geometry,
            });
        }
    }

    let (min_lat, min_lon, max_lat, max_lon) = read_shard_bbox(&conn, &entities);
    let router_admins = enrich_router_admins_from_admin_attrs(
        &conn,
        shard_idx_for_router,
        0.5 * (min_lat + max_lat),
        0.5 * (min_lon + max_lon),
        router_admins,
    )?;

    // 2. Load attributes + attr_entity_cells postings.
    let mut attr_meta: HashMap<i64, (String, f64, S2Footprint)> = HashMap::new();
    let mut attr_norms: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT attr_id, norm, idf, footprint FROM attributes")?;
        let rows = stmt.query_map([], |r| {
            let aid: i64 = r.get(0)?;
            let norm: String = r.get(1)?;
            let idf: f64 = r.get(2)?;
            let fp_bytes: Vec<u8> = r.get(3)?;
            Ok((aid, norm, idf, fp_bytes))
        })?;
        for row in rows {
            let (aid, norm, idf, fp_bytes) = row?;
            let fp = S2Footprint::from_bytes(&fp_bytes).unwrap_or_default();
            attr_norms.push(norm.clone());
            attr_meta.insert(aid, (norm, idf, fp));
        }
    }

    let mut postings_by_attr: HashMap<i64, Vec<(u64, i64)>> = HashMap::with_capacity(attr_meta.len());
    {
        let mut stmt =
            conn.prepare("SELECT attr_id, cell_id, entity_id FROM attr_entity_cells")?;
        let rows = stmt.query_map([], |r| {
            let aid: i64 = r.get(0)?;
            let cell_i64: i64 = r.get(1)?;
            let eid: i64 = r.get(2)?;
            Ok((aid, sqlite_i64_to_cell(cell_i64), eid))
        })?;
        for row in rows {
            let (aid, cell, eid) = row?;
            postings_by_attr.entry(aid).or_default().push((cell, eid));
        }
    }

    let mut attrs: Vec<ShardInputAttr> = Vec::with_capacity(attr_meta.len());
    for (aid, (norm, idf, footprint)) in attr_meta {
        if let Some(postings) = postings_by_attr.remove(&aid) {
            attrs.push(ShardInputAttr {
                norm,
                idf,
                footprint,
                postings,
            });
        }
    }

    // 3. Load exact rooftop addresses from `core.db`.
    let mut addrs: Vec<ShardInputAddr> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT street_entity_id, housenumber, lat, lon, postcode FROM addresses",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ShardInputAddr {
                orig_street_id: r.get(0)?,
                housenumber: r.get(1)?,
                lat: r.get(2)?,
                lon: r.get(3)?,
                postcode: r.get(4)?,
                is_parcel: false,
                apn: String::new(),
            })
        })?;
        for row in rows {
            addrs.push(row?);
        }
    }

    // 4. Merge cadastral parcels (`parcels.db` sidecar if present, else `core.db` parcels table)
    //    directly into Tier-1 rooftops with APN attached!
    let load_parcels = |pconn: &Connection, out: &mut Vec<ShardInputAddr>| -> Result<()> {
        let has_table: bool = pconn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='parcels'",
                [],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if !has_table {
            return Ok(());
        }
        let mut stmt = pconn.prepare(
            "SELECT street_entity_id, from_number, to_number, apn_display, lat, lon, postcode
             FROM parcels
             WHERE street_entity_id IS NOT NULL AND from_number != ''",
        )?;
        let rows = stmt.query_map([], |r| {
            let sid: i64 = r.get(0)?;
            let from_hn: String = r.get(1)?;
            let to_hn: String = r.get(2)?;
            let apn: String = r.get(3)?;
            let lat: f64 = r.get(4)?;
            let lon: f64 = r.get(5)?;
            let pc: String = r.get(6)?;
            Ok((sid, from_hn, to_hn, apn, lat, lon, pc))
        })?;
        for row in rows {
            let (sid, from_hn, to_hn, apn, lat, lon, pc) = row?;
            out.push(ShardInputAddr {
                orig_street_id: sid,
                housenumber: from_hn.clone(),
                lat,
                lon,
                postcode: pc.clone(),
                is_parcel: true,
                apn: apn.clone(),
            });
            if !to_hn.is_empty() && !to_hn.eq_ignore_ascii_case(&from_hn) {
                out.push(ShardInputAddr {
                    orig_street_id: sid,
                    housenumber: to_hn,
                    lat,
                    lon,
                    postcode: pc,
                    is_parcel: true,
                    apn,
                });
            }
        }
        Ok(())
    };

    if let Some(pp) = parcels_path {
        if pp.exists() {
            let pconn = Connection::open_with_flags(pp, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("opening parcels sidecar {}", pp.display()))?;
            load_parcels(&pconn, &mut addrs)?;
        }
    } else {
        load_parcels(&conn, &mut addrs)?;
    }

    let stats = if opts.format_version >= 3 {
        write_shard_txg_v3(
            out_txg,
            shard_id,
            entities,
            attrs,
            addrs,
            opts.compression,
        )?
    } else {
        write_shard_txg(
            out_txg,
            shard_id,
            entities,
            attrs,
            addrs,
            opts.compression,
        )?
    };

    Ok(TxgShardExportResult {
        shard_id: shard_id.to_string(),
        rel_path: rel_path.to_string(),
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        stats,
        attr_norms,
        router_admins,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

/// Convert a partitioned `data/global` directory (or a `--shards` subset) into a complete
/// HTTP-Range-ready `out_dir/{router.txg, shards/<id>.txg}` tree (TXG v2 Deflate default).
pub fn pack_directory_to_txg(
    from_dir: &Path,
    out_dir: &Path,
    only_shards: Option<&[String]>,
    jobs: usize,
) -> Result<TxgPackReport> {
    pack_directory_to_txg_with_opts(from_dir, out_dir, only_shards, jobs, TxgPackOptions::default())
}

/// Convert a partitioned `data/global` directory into TXG v2 or TXG v3 (`Deflate`/`Lz4`/`None`).
pub fn pack_directory_to_txg_with_opts(
    from_dir: &Path,
    out_dir: &Path,
    only_shards: Option<&[String]>,
    jobs: usize,
    opts: TxgPackOptions,
) -> Result<TxgPackReport> {
    let t0 = Instant::now();
    let shards_root = from_dir.join("shards");
    let mut inputs: Vec<(String, PathBuf, Option<PathBuf>)> = Vec::new();

    if from_dir.is_file() {
        let sid = from_dir
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("shard")
            .to_string();
        let parcels = from_dir.parent().map(|p| p.join("parcels.db")).filter(|p| p.exists());
        inputs.push((sid, from_dir.to_path_buf(), parcels));
    } else if shards_root.is_dir() {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&shards_root)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir() && p.join("core.db").exists())
            .collect();
        dirs.sort();
        for d in dirs {
            let sid = d
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if let Some(filter) = only_shards {
                if !filter.iter().any(|x| x == &sid) {
                    continue;
                }
            }
            let core = d.join("core.db");
            let parcels = d.join("parcels.db");
            inputs.push((sid, core, parcels.exists().then_some(parcels)));
        }
    } else if from_dir.join("core.db").exists() {
        let sid = from_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("shard")
            .to_string();
        let parcels = from_dir.join("parcels.db");
        inputs.push((sid, from_dir.join("core.db"), parcels.exists().then_some(parcels)));
    }

    if inputs.is_empty() {
        bail!("no SQLite shards found under {}", from_dir.display());
    }
    if opts.format_version < 3 && inputs.len() > 128 {
        bail!("TXG v2 router supports up to 128 shards (found {}; use --format v3 for >128)", inputs.len());
    }
    if inputs.len() > u16::MAX as usize {
        bail!("TXG router supports up to 65,535 shards (found {})", inputs.len());
    }

    std::fs::create_dir_all(out_dir.join("shards"))?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .build()?;

    let total_shards = inputs.len();
    let done_count = std::sync::atomic::AtomicUsize::new(0);
    let attr_sets_shared: std::sync::Mutex<HashMap<String, ShardSet>> =
        std::sync::Mutex::new(HashMap::new());
    let all_admins_shared: std::sync::Mutex<Vec<RouterAdminRow>> =
        std::sync::Mutex::new(Vec::new());

    let exported: Result<Vec<TxgShardExportResult>> = pool.install(|| {
        inputs
            .par_iter()
            .enumerate()
            .map(|(idx, (sid, core, parcels))| {
                let rel = format!("shards/{sid}.txg");
                let out_txg = out_dir.join(&rel);
                let mut res = export_sqlite_shard_to_txg_with_opts(
                    sid,
                    core,
                    parcels.as_deref(),
                    &out_txg,
                    &rel,
                    idx as u16,
                    opts,
                )?;
                let sid_u16 = idx as u16;
                {
                    let mut map = attr_sets_shared.lock().unwrap();
                    for norm in res.attr_norms.drain(..) {
                        map.entry(norm).or_default().insert(sid_u16);
                    }
                }
                {
                    let mut adm = all_admins_shared.lock().unwrap();
                    adm.append(&mut res.router_admins);
                }
                let n = done_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if total_shards >= 10 && (n % 8 == 0 || n == total_shards) {
                    eprintln!(
                        "  [{n:3}/{total_shards}] packed {:14} -> {:6.1} MB ({:.1}s)",
                        res.shard_id,
                        res.stats.file_bytes as f64 / 1e6,
                        res.elapsed_secs
                    );
                }
                Ok(res)
            })
            .collect()
    });
    let shards = exported?;
    let attr_sets = attr_sets_shared.into_inner().unwrap();
    let all_admins = all_admins_shared.into_inner().unwrap();

    let mut catalog: Vec<ShardCatalogEntry> = Vec::with_capacity(shards.len());
    let mut total_bytes: u64 = 0;

    for s in &shards {
        total_bytes += s.stats.file_bytes;
        catalog.push(ShardCatalogEntry {
            shard_id: s.shard_id.clone(),
            rel_path: s.rel_path.clone(),
            min_lat: s.min_lat,
            min_lon: s.min_lon,
            max_lat: s.max_lat,
            max_lon: s.max_lon,
            entity_count: s.stats.entity_count,
            address_count: s.stats.address_count,
            shard_root_end: s.stats.root_end_offset,
        });
    }

    let router_attrs: Vec<AttrShardRow> = attr_sets
        .into_iter()
        .map(|(attr_norm, shard_set)| AttrShardRow {
            attr_norm,
            shard_mask: shard_set.lo,
            shard_set,
            top_shards: Vec::new(),
        })
        .collect();
    let router_stats = if opts.format_version >= 3 {
        write_router_txg_v3(
            &out_dir.join("router.txg"),
            catalog,
            router_attrs,
            all_admins,
            opts.compression,
        )?
    } else {
        write_router_txg(
            &out_dir.join("router.txg"),
            catalog,
            router_attrs,
            all_admins,
            opts.compression,
        )?
    };
    total_bytes += router_stats.file_bytes;

    Ok(TxgPackReport {
        shards,
        router: Some(router_stats),
        total_bytes,
        elapsed_secs: t0.elapsed().as_secs_f64(),
    })
}

/// Fast rebuild of `out_dir/router.txg` only (keeping existing `out_dir/shards/*.txg` untouched),
/// refreshing shard bounding boxes (`meta`) and full `admin_attrs` exonym/landmark prominence tables.
pub fn repack_router_txg(
    from_dir: &Path,
    out_dir: &Path,
    only_shards: Option<&[String]>,
    jobs: usize,
) -> Result<RouterWriteStats> {
    use std::io::Read;
    let shards_root = from_dir.join("shards");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&shards_root)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir() && p.join("core.db").exists())
        .collect();
    dirs.sort();
    let mut inputs: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    for d in dirs {
        let sid = d.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        if let Some(filter) = only_shards {
            if !filter.iter().any(|x| x == &sid) {
                continue;
            }
        }
        let txg_path = out_dir.join("shards").join(format!("{sid}.txg"));
        if !txg_path.exists() {
            bail!("missing existing shard TXG {}", txg_path.display());
        }
        inputs.push((sid, d.join("core.db"), txg_path));
    }
    if inputs.is_empty() || inputs.len() > 128 {
        bail!("invalid shard count {} for router.txg", inputs.len());
    }

    let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs.max(1)).build()?;
    let attr_sets_shared: std::sync::Mutex<HashMap<String, ShardSet>> =
        std::sync::Mutex::new(HashMap::new());
    let all_admins_shared: std::sync::Mutex<Vec<RouterAdminRow>> =
        std::sync::Mutex::new(Vec::new());
    let detected_v3 = std::sync::atomic::AtomicBool::new(false);
    let detected_codec = std::sync::Mutex::new(Compression::Deflate);

    let catalog: Result<Vec<ShardCatalogEntry>> = pool.install(|| {
        inputs
            .par_iter()
            .enumerate()
            .map(|(idx, (sid, core_path, txg_path))| {
                let mut f = std::fs::File::open(txg_path)?;
                let mut hbuf = [0u8; HEADER_SIZE];
                f.read_exact(&mut hbuf)?;
                let hdr = ShardHeader::from_bytes(&hbuf)?;
                if hdr.version >= 3 {
                    detected_v3.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                *detected_codec.lock().unwrap() = hdr.compression;

                let conn = Connection::open_with_flags(core_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .with_context(|| format!("opening {}", core_path.display()))?;
                let (min_lat, min_lon, max_lat, max_lon) = read_shard_bbox(&conn, &[]);
                let center_lat = 0.5 * (min_lat + max_lat);
                let center_lon = 0.5 * (min_lon + max_lon);

                let mut primary_admins: Vec<RouterAdminRow> = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT layer, name, lat, lon, popularity FROM entities
                         WHERE (layer IN (0, 1, 2, 3, 5, 6) AND popularity >= 0.48)
                            OR (layer = 10 AND popularity >= 0.72)",
                    )?;
                    let rows = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)? as u8,
                            r.get::<_, String>(1)?,
                            r.get::<_, f64>(2)?,
                            r.get::<_, f64>(3)?,
                            r.get::<_, f64>(4)?,
                        ))
                    })?;
                    for row in rows {
                        let (layer, name, lat, lon, pop) = row?;
                        let norm = normalize_attribute(&name);
                        if norm.len() >= 2 {
                            primary_admins.push(RouterAdminRow {
                                name_norm: norm,
                                display_name: name,
                                layer,
                                pop_q8: (pop.clamp(0.0, 1.0) * 255.0).round() as u8,
                                shard_idx: idx as u16,
                                lat,
                                lon,
                            });
                        }
                    }
                }
                let mut shard_admins = enrich_router_admins_from_admin_attrs(
                    &conn,
                    idx as u16,
                    center_lat,
                    center_lon,
                    primary_admins,
                )?;

                let mut attr_norms: Vec<String> = Vec::new();
                {
                    let mut stmt = conn.prepare("SELECT norm FROM attributes")?;
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    for r in rows {
                        attr_norms.push(r?);
                    }
                }

                let sid_u16 = idx as u16;
                {
                    let mut map = attr_sets_shared.lock().unwrap();
                    for norm in attr_norms {
                        map.entry(norm).or_default().insert(sid_u16);
                    }
                }
                {
                    let mut adm = all_admins_shared.lock().unwrap();
                    adm.append(&mut shard_admins);
                }

                // For TXS3 shards, include contiguous `admin_names_block` in `shard_root_end`!
                let mut shard_root_end = (hdr.root_offset + hdr.root_comp_len) as u32;
                if hdr.version >= 3 {
                    let mut root_comp = vec![0u8; hdr.root_comp_len as usize];
                    if f.read_exact(&mut root_comp).is_ok() {
                        if let Ok(raw_r) = texspace_txg::codec::decompress_block(
                            &root_comp,
                            hdr.compression,
                            hdr.root_raw_len as usize,
                        ) {
                            if let Ok(sr) = texspace_txg::ShardRoot::decode_versioned(
                                &raw_r,
                                hdr.version,
                                hdr.compression,
                                hdr.root_offset + hdr.root_comp_len,
                            ) {
                                if !sr.admin_names_block.is_empty() {
                                    shard_root_end = shard_root_end
                                        .saturating_add(sr.admin_names_block.comp_len);
                                }
                            }
                        }
                    }
                }

                Ok(ShardCatalogEntry {
                    shard_id: sid.clone(),
                    rel_path: format!("shards/{sid}.txg"),
                    min_lat,
                    min_lon,
                    max_lat,
                    max_lon,
                    entity_count: hdr.entity_count,
                    address_count: hdr.address_count,
                    shard_root_end,
                })
            })
            .collect()
    });

    let catalog = catalog?;
    let attr_sets = attr_sets_shared.into_inner().unwrap();
    let all_admins = all_admins_shared.into_inner().unwrap();
    let router_attrs: Vec<AttrShardRow> = attr_sets
        .into_iter()
        .map(|(attr_norm, shard_set)| AttrShardRow {
            attr_norm,
            shard_mask: shard_set.lo,
            shard_set,
            top_shards: Vec::new(),
        })
        .collect();
    let codec = *detected_codec.lock().unwrap();
    if detected_v3.load(std::sync::atomic::Ordering::Relaxed) {
        write_router_txg_v3(
            &out_dir.join("router.txg"),
            catalog,
            router_attrs,
            all_admins,
            codec,
        )
    } else {
        write_router_txg(
            &out_dir.join("router.txg"),
            catalog,
            router_attrs,
            all_admins,
            codec,
        )
    }
}

/// Pack a SQLite offline timezone database (`data/global/tz.db`) into a cloud-native HTTP-Range
/// `tz.txg` archive (`~2.5-3.5 MB`) for zero-server Browser/Worker/CLI timezone lookups.
pub fn pack_tz_db_to_txg(tz_db: &Path, out_path: &Path) -> Result<texspace_txg::TzWriteStats> {
    use geo::Geometry;
    use rusqlite::{Connection, OpenFlags};
    use std::collections::HashMap;
    use texspace_spatial::wkb::decode_wkb;
    use texspace_txg::{TzPolyInput, TzZoneInput, write_tz_txg};

    let conn = Connection::open_with_flags(
        tz_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut zones: Vec<TzZoneInput> = Vec::new();
    let mut id_to_idx: HashMap<i64, u16> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT zone_id, tzid, tzif FROM tz_zones ORDER BY zone_id")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (zid, tzid, tzif) = row?;
            let idx = zones.len() as u16;
            id_to_idx.insert(zid, idx);
            zones.push(TzZoneInput { tzid, tzif });
        }
    }

    let mut polys: Vec<TzPolyInput> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT zone_id, wkb FROM tz_polys ORDER BY poly_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for row in rows {
            let (zid, wkb) = row?;
            let Some(&zone_idx) = id_to_idx.get(&zid) else {
                continue;
            };
            match decode_wkb(&wkb) {
                Ok(Geometry::Polygon(p)) => polys.push(TzPolyInput { zone_idx, polygon: p }),
                Ok(Geometry::MultiPolygon(mp)) => {
                    for p in mp.0 {
                        polys.push(TzPolyInput { zone_idx, polygon: p });
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_tz_txg(out_path, &zones, &polys)
}
