//! SQLite-to-TXG v1 converter (`core.db` + optional `parcels.db` -> `<shard>.txg` + `router.txg`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use geo::Geometry;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use texspace_spatial::{
    Footprint, S2Footprint, cover_point, haversine_meters, sqlite_i64_to_cell, wkb,
};
use texspace_text::{
    are_opposite_directionals, extract_street_directional, is_international_postal_token,
    normalize_attribute, pack_entity_aliases, strip_street_suffix,
};
use texspace_txg::{
    AttrShardRow, Compression, HEADER_SIZE, RouterAdminRow, RouterWriteStats, ShardCatalogEntry,
    ShardHeader, ShardInputAddr, ShardInputAttr, ShardInputEntity, ShardSet, ShardWriteStats,
    TXG_VERSION, write_router_txg, write_shard_txg,
};

#[derive(Clone, Copy, Debug)]
pub struct TxgPackOptions {
    /// Archive format version (`4` = TXG v4: `TXGR\x04` / `TXGS\x04`).
    pub format_version: u8,
    /// Block compression codec (`Deflate` for CDN/browser, `Lz4` for local NVMe `mmap`).
    pub compression: Compression,
}

impl Default for TxgPackOptions {
    fn default() -> Self {
        Self {
            format_version: TXG_VERSION,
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
    pub postal_proms: Vec<(String, u8)>,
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
             WHERE (layer IN (0, 1, 2, 3, 4, 5, 6) AND pop >= 0.48)
                OR (layer = 8 AND pop >= 0.55)
                OR (layer = 10 AND pop >= 0.62)",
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
        let mut lookup_exact = conn.prepare(
            "SELECT e.name, e.lat, e.lon
             FROM attributes a
             JOIN attr_entity_cells c ON c.attr_id = a.attr_id
             JOIN entities e ON e.entity_id = c.entity_id
             WHERE a.norm = ?1 AND e.layer = ?2
             ORDER BY e.popularity DESC
             LIMIT 1",
        )?;
        let mut lookup_any = conn.prepare(
            "SELECT e.name, e.lat, e.lon
             FROM attributes a
             JOIN attr_entity_cells c ON c.attr_id = a.attr_id
             JOIN entities e ON e.entity_id = c.entity_id
             WHERE a.norm = ?1 AND e.layer IN (0, 1, 2, 3, 4, 5, 6, 8, 10)
             ORDER BY e.popularity DESC
             LIMIT 1",
        )?;
        for (norm, layer, _pop, pop_q8) in pending {
            let (disp, lat, lon) = lookup_exact
                .query_row(rusqlite::params![&norm, layer as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))
                })
                .or_else(|_| {
                    lookup_any.query_row(rusqlite::params![&norm], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))
                    })
                })
                .ok()
                .filter(|(_, la, lo)| la.is_finite() && lo.is_finite())
                .unwrap_or_else(|| (norm.clone(), center_lat, center_lon));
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

/// Upgrade `LAYER_POSTALCODE` (`layer = 7`) entity popularity from actual in-shard address density
/// AND statistically detect single-house cross-region OSM typo postcodes (`<= 2` addresses,
/// `popularity <= 0.35`, and 2-digit prefix share `< 0.5%` of a `>= 100` 5-digit shard) so
/// mistyped rural houses never hijack cross-shard routing or bare postcode disambiguation!
fn sanitize_and_score_postcodes(
    entities: &mut Vec<ShardInputEntity>,
    addrs: &[ShardInputAddr],
    attrs: &mut Vec<ShardInputAttr>,
) -> std::collections::HashSet<String> {
    struct AddrPcCluster {
        lats: Vec<f64>,
        lons: Vec<f64>,
        raw_counts: HashMap<String, usize>,
    }
    let mut addr_clusters: HashMap<String, AddrPcCluster> = HashMap::new();
    for a in addrs {
        if a.is_range_anchor || a.postcode.is_empty() || !a.lat.is_finite() || !a.lon.is_finite() {
            continue;
        }
        let norm = normalize_attribute(&a.postcode);
        if norm.len() < 3
            || norm.len() > 12
            || !norm.bytes().any(|b| b.is_ascii_digit())
            || norm.split_whitespace().count() > 2
            || norm.bytes().all(|b| b == b'0' || b == b' ')
        {
            continue;
        }
        let entry = addr_clusters.entry(norm).or_insert_with(|| AddrPcCluster {
            lats: Vec::new(),
            lons: Vec::new(),
            raw_counts: HashMap::new(),
        });
        entry.lats.push(a.lat);
        entry.lons.push(a.lon);
        let raw_disp = a.postcode.trim().to_string();
        if !raw_disp.is_empty() {
            *entry.raw_counts.entry(raw_disp).or_insert(0) += 1;
        }
    }
    let mut n_5d_total = 0usize;
    let mut n_5d_spaced = 0usize;
    let mut n_5d_unspaced = 0usize;
    let mut pfx_counts: HashMap<[u8; 2], usize> = HashMap::new();
    for e in entities.iter() {
        if e.layer != 7 {
            continue;
        }
        let tr = e.name.trim();
        let tb = tr.as_bytes();
        if tb.len() == 6
            && tb[3] == b' '
            && tb[0..3].iter().all(|c| c.is_ascii_digit())
            && tb[4..6].iter().all(|c| c.is_ascii_digit())
        {
            n_5d_spaced += 1;
        } else if tb.len() == 5 && tb.iter().all(|c| c.is_ascii_digit()) {
            n_5d_unspaced += 1;
        }
        let norm = normalize_attribute(&e.name);
        let b = norm.as_bytes();
        if b.len() == 5 && b.iter().all(|c| c.is_ascii_digit()) {
            n_5d_total += 1;
            *pfx_counts.entry([b[0], b[1]]).or_insert(0) += 1;
        }
    }
    let canonical_5d_spaced = n_5d_spaced >= 100 && n_5d_spaced > n_5d_unspaced;
    let mut typo_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut valid_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut existing_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let denom = 50_001.0_f64.ln();
    for e in entities.iter_mut() {
        if e.layer != 7 {
            continue;
        }
        if canonical_5d_spaced {
            let tr = e.name.trim();
            let tb = tr.as_bytes();
            if tb.len() == 5 && tb.iter().all(|c| c.is_ascii_digit()) {
                e.name = format!("{} {}", &tr[..3], &tr[3..]);
            }
        }
        let norm = normalize_attribute(&e.name);
        if !norm.is_empty() {
            existing_pcs.insert(norm.clone());
            if norm.contains(' ') {
                let compact: String = norm.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.len() >= 4 {
                    existing_pcs.insert(compact);
                }
            }
        }
        let acnt = addr_clusters
            .get(&norm)
            .map(|c| c.lats.len())
            .unwrap_or(0)
            .max(if norm.contains(' ') {
                let compact: String = norm.chars().filter(|c| !c.is_whitespace()).collect();
                addr_clusters.get(&compact).map(|c| c.lats.len()).unwrap_or(0)
            } else {
                0
            });
        if acnt > 0 {
            let addr_pop = 0.28 + 0.44 * ((1.0 + acnt as f64).ln() / denom).min(1.0);
            if acnt >= 100 {
                if addr_pop > e.popularity {
                    e.popularity = addr_pop;
                }
            } else {
                e.popularity = e.popularity.min(addr_pop + 0.06).max(addr_pop);
            }
        }
        let b = norm.as_bytes();
        let is_5d = b.len() == 5 && b.iter().all(|c| c.is_ascii_digit());
        let is_prefix_outlier = is_5d
            && n_5d_total >= 100
            && pfx_counts.get(&[b[0], b[1]]).copied().unwrap_or(0) * 400 < n_5d_total;
        if is_prefix_outlier && acnt <= 2 && e.popularity <= 0.36 {
            e.popularity = 0.12;
            typo_pcs.insert(norm);
        } else if !norm.is_empty() {
            valid_pcs.insert(norm);
        }
    }
    typo_pcs.retain(|k| !valid_pcs.contains(k));

    // Synthesize missing `LAYER_POSTALCODE` entities for well-supported address clusters
    // (`>= 10` spatially coherent addresses in `addresses`/`parcels` that lack an explicit OSM
    // postalcode entity, e.g. OpenAddresses-only ZIPs/postcodes across US/CA/BR/BE/AU/DK/etc.).
    let mut next_eid = entities
        .iter()
        .map(|e| e.orig_entity_id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut synth_postings: HashMap<String, Vec<(u64, i64)>> = HashMap::new();
    let mut sorted_missing: Vec<(String, AddrPcCluster)> = addr_clusters
        .into_iter()
        .filter(|(norm, cl)| cl.lats.len() >= 10 && !existing_pcs.contains(norm))
        .collect();
    sorted_missing.sort_by(|a, b| a.0.cmp(&b.0));

    for (norm, mut cl) in sorted_missing {
        let count = cl.lats.len();
        cl.lats.sort_by(f64::total_cmp);
        cl.lons.sort_by(f64::total_cmp);
        let q25 = count / 4;
        let q75 = (count * 3) / 4;
        let lat_iqr = cl.lats[q75] - cl.lats[q25];
        let lon_iqr = cl.lons[q75] - cl.lons[q25];
        if lat_iqr > 1.0 || lon_iqr > 1.5 {
            continue;
        }
        let med_lat = cl.lats[count / 2];
        let med_lon = cl.lons[count / 2];
        let mut dists: Vec<f64> = cl
            .lats
            .iter()
            .zip(cl.lons.iter())
            .step_by((count / 64).max(1))
            .map(|(&la, &lo)| haversine_meters(med_lat, med_lon, la, lo))
            .collect();
        dists.sort_by(f64::total_cmp);
        let r90 = dists
            .get((dists.len() * 9) / 10)
            .copied()
            .unwrap_or(1_500.0)
            .clamp(400.0, 25_000.0);
        let fp = cover_point(med_lat, med_lon, r90, 8);
        if fp.cells().is_empty() {
            continue;
        }
        let mut disp_name = cl
            .raw_counts
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
            .map(|(k, _)| k)
            .unwrap_or_else(|| norm.to_uppercase());
        if canonical_5d_spaced {
            let tb = disp_name.trim().as_bytes();
            if tb.len() == 5 && tb.iter().all(|c| c.is_ascii_digit()) {
                let t = disp_name.trim();
                disp_name = format!("{} {}", &t[..3], &t[3..]);
            }
        }
        let addr_pop = 0.28 + 0.44 * ((1.0 + count as f64).ln() / denom).min(1.0);
        let eid = next_eid;
        next_eid += 1;
        entities.push(ShardInputEntity {
            orig_entity_id: eid,
            layer: 7,
            source: 1,
            popularity: addr_pop,
            lat: med_lat,
            lon: med_lon,
            name: disp_name,
            geometry: None,
        });
        let mut forms = vec![norm.clone()];
        if norm.contains(' ') {
            let compact: String = norm.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.len() >= 4 && !forms.contains(&compact) {
                forms.push(compact);
            }
        }
        for form in forms {
            let pvec = synth_postings.entry(form).or_default();
            for &cell in fp.cells() {
                pvec.push((cell, eid));
            }
        }
    }

    if !synth_postings.is_empty() {
        let mut attr_idx: HashMap<String, usize> = HashMap::with_capacity(attrs.len());
        for (i, a) in attrs.iter().enumerate() {
            attr_idx.insert(a.norm.clone(), i);
        }
        let total_ents = entities.len().max(1) as f64;
        for (norm, mut posts) in synth_postings {
            posts.sort_unstable();
            posts.dedup();
            if let Some(&idx) = attr_idx.get(&norm) {
                let a = &mut attrs[idx];
                let mut cells: Vec<u64> = a.footprint.cells().to_vec();
                for &(c, _) in &posts {
                    cells.push(c);
                }
                a.postings.append(&mut posts);
                a.postings.sort_unstable();
                a.postings.dedup();
                let mut fp = S2Footprint::from_raw_cells(cells);
                fp.coarsen_to_max_cells(48);
                a.footprint = fp;
                let df = a.postings.len().max(1) as f64;
                a.idf = (total_ents / df).ln().max(0.5);
            } else {
                let cells: Vec<u64> = posts.iter().map(|&(c, _)| c).collect();
                let mut footprint = S2Footprint::from_raw_cells(cells);
                footprint.coarsen_to_max_cells(48);
                let df = posts.len().max(1) as f64;
                let idf = (total_ents / df).ln().max(0.5);
                attrs.push(ShardInputAttr {
                    norm,
                    idf,
                    footprint,
                    postings: posts,
                });
            }
        }
    }

    typo_pcs
}

/// Compute data-driven global prominence (`0..=255`) for each `LAYER_POSTALCODE` (`layer = 7`)
/// in a shard from its address-calibrated popularity and tight enclosing city prominence (`<= 15 km`),
/// excluding statistical single-house cross-region OSM typos (`popularity < 0.20`).
fn collect_shard_postal_prominence(entities: &[ShardInputEntity]) -> Vec<(String, u8)> {
    let mut cities: Vec<(f64, f64, f64)> = Vec::new();
    let mut regions: Vec<(f64, f64, f64)> = Vec::new();
    for e in entities {
        if !e.lat.is_finite() || !e.lon.is_finite() {
            continue;
        }
        if e.layer == 3 && e.popularity >= 0.45 {
            cities.push((e.lat, e.lon, e.popularity.clamp(0.0, 1.0)));
        } else if e.layer == 1 && e.popularity >= 0.50 {
            regions.push((e.lat, e.lon, e.popularity.clamp(0.0, 1.0)));
        }
    }

    let mut best: HashMap<String, u8> = HashMap::new();
    for e in entities {
        if e.layer != 7 || e.popularity < 0.20 || !e.lat.is_finite() || !e.lon.is_finite() {
            continue;
        }
        let norm = normalize_attribute(&e.name);
        if norm.len() < 3 {
            continue;
        }
        let mut metro_pop = 0.0_f64;
        for &(cla, clo, cpop) in &cities {
            if (e.lat - cla).abs() > 0.25 || (e.lon - clo).abs() > 0.40 {
                continue;
            }
            let d_km = haversine_meters(e.lat, e.lon, cla, clo) / 1000.0;
            if d_km <= 18.0 {
                let s = cpop / (1.0 + (d_km - 5.0).max(0.0) / 7.0);
                if s > metro_pop {
                    metro_pop = s;
                }
            }
        }
        if metro_pop < 0.25 {
            for &(rla, rlo, rpop) in &regions {
                if (e.lat - rla).abs() > 1.5 || (e.lon - rlo).abs() > 2.0 {
                    continue;
                }
                let d_km = haversine_meters(e.lat, e.lon, rla, rlo) / 1000.0;
                if d_km <= 140.0 {
                    let s = rpop * 0.50 / (1.0 + d_km / 80.0);
                    if s > metro_pop {
                        metro_pop = s;
                    }
                }
            }
        }
        let combined = (0.45 * e.popularity.clamp(0.0, 1.0) + 0.55 * metro_pop).clamp(0.05, 0.99);
        let q8 = (combined * 255.0).round() as u8;
        best.entry(norm.clone())
            .and_modify(|v| *v = (*v).max(q8))
            .or_insert(q8);
        if norm.contains(' ') {
            let compact = norm.replace(' ', "");
            if compact.len() >= 4 {
                let compact_q8 = ((q8 as f64) * 0.82).round() as u8;
                best.entry(compact)
                    .and_modify(|v| *v = (*v).max(compact_q8))
                    .or_insert(compact_q8);
            }
        }
    }
    best.into_iter().collect()
}

type PostalProminenceResult = (Vec<(String, u8)>, std::collections::HashSet<String>);
type StreetTileMap = HashMap<(String, i32, i32), Vec<(i64, f64, f64)>>;

fn collect_shard_postal_prominence_from_conn(conn: &Connection) -> Result<PostalProminenceResult> {
    let mut addr_stats: HashMap<String, (usize, f64, f64)> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT postcode, COUNT(*), AVG(lat), AVG(lon) FROM addresses WHERE postcode != '' GROUP BY postcode",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
            ))
        })?;
        for row in rows {
            let (pc, cnt, avg_lat, avg_lon) = row?;
            let norm = normalize_attribute(&pc);
            if norm.len() >= 3 && norm.len() <= 12 && cnt > 0 && avg_lat.is_finite() && avg_lon.is_finite() {
                let c = cnt as usize;
                let e = addr_stats.entry(norm).or_insert((0, 0.0, 0.0));
                let tot = e.0 + c;
                e.1 = (e.1 * e.0 as f64 + avg_lat * c as f64) / tot as f64;
                e.2 = (e.2 * e.0 as f64 + avg_lon * c as f64) / tot as f64;
                e.0 = tot;
            }
        }
    }
    let mut pseudo: Vec<ShardInputEntity> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT layer, name, lat, lon, popularity FROM entities
             WHERE layer = 7 OR (layer = 3 AND popularity >= 0.45) OR (layer = 1 AND popularity >= 0.50)",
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
            pseudo.push(ShardInputEntity {
                orig_entity_id: 0,
                layer,
                source: 0,
                name,
                lat,
                lon,
                popularity: pop,
                geometry: None,
            });
        }
    }
    let mut n_5d_total = 0usize;
    let mut n_5d_spaced = 0usize;
    let mut n_5d_unspaced = 0usize;
    let mut pfx_counts: HashMap<[u8; 2], usize> = HashMap::new();
    for e in &pseudo {
        if e.layer == 7 {
            let tr = e.name.trim();
            let tb = tr.as_bytes();
            if tb.len() == 6
                && tb[3] == b' '
                && tb[0..3].iter().all(|c| c.is_ascii_digit())
                && tb[4..6].iter().all(|c| c.is_ascii_digit())
            {
                n_5d_spaced += 1;
            } else if tb.len() == 5 && tb.iter().all(|c| c.is_ascii_digit()) {
                n_5d_unspaced += 1;
            }
            let norm = normalize_attribute(&e.name);
            let b = norm.as_bytes();
            if b.len() == 5 && b.iter().all(|c| c.is_ascii_digit()) {
                n_5d_total += 1;
                *pfx_counts.entry([b[0], b[1]]).or_insert(0) += 1;
            }
        }
    }
    let canonical_5d_spaced = n_5d_spaced >= 100 && n_5d_spaced > n_5d_unspaced;
    let mut typo_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut valid_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut existing_pcs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let denom = 50_001.0_f64.ln();
    for e in &mut pseudo {
        if e.layer != 7 {
            continue;
        }
        if canonical_5d_spaced {
            let tr = e.name.trim();
            let tb = tr.as_bytes();
            if tb.len() == 5 && tb.iter().all(|c| c.is_ascii_digit()) {
                e.name = format!("{} {}", &tr[..3], &tr[3..]);
            }
        }
        let norm = normalize_attribute(&e.name);
        if !norm.is_empty() {
            existing_pcs.insert(norm.clone());
            if norm.contains(' ') {
                let compact: String = norm.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.len() >= 4 {
                    existing_pcs.insert(compact);
                }
            }
        }
        let acnt = addr_stats
            .get(&norm)
            .map(|s| s.0)
            .unwrap_or(0)
            .max(if norm.contains(' ') {
                let compact: String = norm.chars().filter(|c| !c.is_whitespace()).collect();
                addr_stats.get(&compact).map(|s| s.0).unwrap_or(0)
            } else {
                0
            });
        if acnt > 0 {
            let addr_pop = 0.28 + 0.44 * ((1.0 + acnt as f64).ln() / denom).min(1.0);
            if acnt >= 100 {
                if addr_pop > e.popularity {
                    e.popularity = addr_pop;
                }
            } else {
                e.popularity = e.popularity.min(addr_pop + 0.06).max(addr_pop);
            }
        }
        let b = norm.as_bytes();
        let is_5d = b.len() == 5 && b.iter().all(|c| c.is_ascii_digit());
        let is_prefix_outlier = is_5d
            && n_5d_total >= 100
            && pfx_counts.get(&[b[0], b[1]]).copied().unwrap_or(0) * 400 < n_5d_total;
        if is_prefix_outlier && acnt <= 2 && e.popularity <= 0.36 {
            e.popularity = 0.12;
            typo_pcs.insert(norm);
        } else if !norm.is_empty() {
            valid_pcs.insert(norm);
        }
    }
    for (norm, (acnt, lat, lon)) in addr_stats {
        if acnt >= 10
            && !existing_pcs.contains(&norm)
            && norm.bytes().any(|b| b.is_ascii_digit())
            && norm.split_whitespace().count() <= 2
            && !norm.bytes().all(|b| b == b'0' || b == b' ')
        {
            let addr_pop = 0.28 + 0.44 * ((1.0 + acnt as f64).ln() / denom).min(1.0);
            let disp = if canonical_5d_spaced
                && norm.len() == 5
                && norm.bytes().all(|b| b.is_ascii_digit())
            {
                format!("{} {}", &norm[..3], &norm[3..])
            } else {
                norm
            };
            pseudo.push(ShardInputEntity {
                orig_entity_id: 0,
                layer: 7,
                source: 1,
                name: disp,
                lat,
                lon,
                popularity: addr_pop,
                geometry: None,
            });
        }
    }
    typo_pcs.retain(|k| !valid_pcs.contains(k));
    Ok((collect_shard_postal_prominence(&pseudo), typo_pcs))
}

fn attach_postal_top_shards(
    attr_norm: &str,
    shard_set: &ShardSet,
    postal_prom_map: &HashMap<String, Vec<(u16, u8)>>,
) -> Vec<(u16, u8)> {
    if shard_set.len() <= 1 {
        return Vec::new();
    }
    let is_postal_attr = (attr_norm.len() == 5 && attr_norm.bytes().all(|b| b.is_ascii_digit()))
        || (attr_norm.len() == 4 && attr_norm.bytes().all(|b| b.is_ascii_digit()))
        || is_international_postal_token(attr_norm)
        || (attr_norm.contains(' ')
            && is_international_postal_token(&attr_norm.replace(' ', "")));
    if !is_postal_attr {
        return Vec::new();
    }
    let Some(cands) = postal_prom_map.get(attr_norm) else {
        return Vec::new();
    };
    let mut filtered: Vec<(u16, u8)> = cands
        .iter()
        .copied()
        .filter(|&(sid, _)| shard_set.contains(sid))
        .collect();
    if filtered.is_empty() {
        return Vec::new();
    }
    filtered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_p = filtered[0].1;
    let tail_p = filtered.last().map(|x| x.1).unwrap_or(0);
    if filtered.len() <= 6 || top_p > tail_p.saturating_add(4) {
        filtered.truncate(3);
        filtered
    } else {
        Vec::new()
    }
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
                wkb::decode_wkb(&wkb_bytes).ok().and_then(|g| {
                    // Reject corrupt giant postal-code bounding boxes (`> 0.6° lat` or `> 0.8° lon`,
                    // e.g. OA-derived boxes stretched > 100 km by a single outlier address) so
                    // `pick_postalcode` never assigns a distant state's ZIP to local streets.
                    if layer == 7 {
                        use geo::BoundingRect;
                        if let Some(rect) = g.bounding_rect() {
                            if (rect.max().y - rect.min().y) > 0.6
                                || (rect.max().x - rect.min().x) > 0.8
                            {
                                return None;
                            }
                        }
                    }
                    Some(g)
                })
            };
            // Collect notable global admin places / macrohoods / neighbourhoods / campuses / landmarks
            // for `router.txg` zero-shard autocomplete & TXR3 inline `top_shards` prominence hints.
            if (matches!(layer, 0..=6) && popularity >= 0.48)
                || (layer == 8 && popularity >= 0.55)
                || (layer == 10 && popularity >= 0.65)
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
                is_range_anchor: false,
                apn: String::new(),
                to_hn: 0,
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
            let range_to = if !to_hn.is_empty() && !to_hn.eq_ignore_ascii_case(&from_hn) {
                let fn_u32 = from_hn
                    .trim()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>()
                    .unwrap_or(0);
                let tn_u32 = to_hn
                    .trim()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>()
                    .unwrap_or(0);
                if fn_u32 > 0 && tn_u32 > fn_u32 && (tn_u32 - fn_u32) <= 12 {
                    tn_u32
                } else {
                    0
                }
            } else {
                0
            };
            out.push(ShardInputAddr {
                orig_street_id: sid,
                housenumber: from_hn.clone(),
                lat,
                lon,
                postcode: pc.clone(),
                is_parcel: true,
                is_range_anchor: false,
                apn: apn.clone(),
                to_hn: range_to,
            });
            if !to_hn.is_empty() && !to_hn.eq_ignore_ascii_case(&from_hn) {
                out.push(ShardInputAddr {
                    orig_street_id: sid,
                    housenumber: to_hn,
                    lat,
                    lon,
                    postcode: pc,
                    is_parcel: true,
                    is_range_anchor: false,
                    apn,
                    to_hn: 0,
                });
            }
        }
        // Also export unattached cadastral parcels (`street_entity_id IS NULL`) strictly for
        // Hilbert `RGEO` reverse tiles (`orig_street_id = 0`, never indexed into forward `ADDR`).
        let mut unatt_stmt = pconn.prepare(
            "SELECT from_number, apn_display, lat, lon, postcode
             FROM parcels
             WHERE street_entity_id IS NULL AND apn_display != ''",
        )?;
        let unatt_rows = unatt_stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in unatt_rows {
            let (from_hn, apn, lat, lon, pc) = row?;
            out.push(ShardInputAddr {
                orig_street_id: 0,
                housenumber: from_hn,
                lat,
                lon,
                postcode: pc,
                is_parcel: true,
                is_range_anchor: false,
                apn,
                to_hn: 0,
            });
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

    // 4b. Stream clean high-confidence commercial venues (branded chains `conf >= 0.80` +
    //     high-confidence dining/hospitality/retail/entertainment `conf >= 0.90`) from local
    //     staged Overture `places.tsv` when available alongside `shards/<shard>/core.db`.
    merge_staged_commercial_venues(
        core_path,
        shard_id,
        (min_lat, min_lon, max_lat, max_lon),
        &mut entities,
        &mut attrs,
    )?;

    // 4b2. Stream official street-block address-range interpolation endpoints (e.g. Public Domain
    //      US Census TIGER/Line `ADDRFEAT` `tiger_ranges.tsv`) as `ADDR_FLAG_RANGE_ANCHOR` rows so
    //      unmapped blocks interpolate to ±30-100m without ever overriding real rooftops or RGEO!
    merge_staged_tiger_ranges(core_path, shard_id, &entities, &attrs, &mut addrs)?;

    // 4c. Address-calibrated postcode popularity, missing postcode synthesis from coherent
    //     address clusters (`>= 10` addrs), and statistical cross-region OSM typo demotion.
    let _typo_pcs = sanitize_and_score_postcodes(&mut entities, &addrs, &mut attrs);

    // 5. Pack-time TEXSPACE attribute enrichment: bake route/highway/transit aliases, collinear
    //    street corridors, and sparse suffix-stem links directly into `ATTR` footprints & postings
    //    so query time remains pure spatial-intersection-first TEXSPACE with zero post-hoc hacks.
    enrich_txg_texspace_attributes(&entities, &addrs, &mut attrs);
    let attr_norms: Vec<String> = attrs.iter().map(|a| a.norm.clone()).collect();
    let postal_proms = collect_shard_postal_prominence(&entities);

    let stats = write_shard_txg(
        out_txg,
        shard_id,
        entities,
        attrs,
        addrs,
        opts.compression,
    )?;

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
        postal_proms,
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
    let postal_prom_shared: std::sync::Mutex<HashMap<String, Vec<(u16, u8)>>> =
        std::sync::Mutex::new(HashMap::new());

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
                {
                    let mut pmap = postal_prom_shared.lock().unwrap();
                    for (norm, q8) in res.postal_proms.drain(..) {
                        pmap.entry(norm).or_default().push((sid_u16, q8));
                    }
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
    let postal_prom_map = postal_prom_shared.into_inner().unwrap();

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
        .map(|(attr_norm, shard_set)| {
            let top_shards = attach_postal_top_shards(&attr_norm, &shard_set, &postal_prom_map);
            AttrShardRow {
                attr_norm,
                shard_mask: shard_set.lo,
                shard_set,
                top_shards,
            }
        })
        .collect();
    let router_stats = write_router_txg(
        &out_dir.join("router.txg"),
        catalog,
        router_attrs,
        all_admins,
        opts.compression,
    )?;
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
    if inputs.is_empty() || inputs.len() > u16::MAX as usize {
        bail!("invalid shard count {} for router.txg", inputs.len());
    }

    let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs.max(1)).build()?;
    let attr_sets_shared: std::sync::Mutex<HashMap<String, ShardSet>> =
        std::sync::Mutex::new(HashMap::new());
    let all_admins_shared: std::sync::Mutex<Vec<RouterAdminRow>> =
        std::sync::Mutex::new(Vec::new());
    let postal_prom_shared: std::sync::Mutex<HashMap<String, Vec<(u16, u8)>>> =
        std::sync::Mutex::new(HashMap::new());
    let detected_codec = std::sync::Mutex::new(Compression::Deflate);

    let catalog: Result<Vec<ShardCatalogEntry>> = pool.install(|| {
        inputs
            .par_iter()
            .enumerate()
            .map(|(idx, (sid, core_path, txg_path))| {
                use std::io::{Seek, SeekFrom};
                let mut f = std::fs::File::open(txg_path)?;
                let mut hbuf = [0u8; HEADER_SIZE];
                f.read_exact(&mut hbuf)?;
                let hdr = ShardHeader::from_bytes(&hbuf)?;
                *detected_codec.lock().unwrap() = hdr.compression;

                let data_base = hdr.root_offset + hdr.root_comp_len;
                let mut root_comp = vec![0u8; hdr.root_comp_len as usize];
                f.read_exact(&mut root_comp)?;
                let raw_r = texspace_txg::codec::decompress_block(
                    &root_comp,
                    hdr.compression,
                    hdr.root_raw_len as usize,
                )?;
                let sr = texspace_txg::ShardRoot::decode(&raw_r, hdr.compression, data_base)?;
                let shard_root_end = (data_base + sr.admin_names_block.comp_len as u64) as u32;

                // Read exact packed `ATTR` norms directly from the TXS4 shard so `router.txg`
                // stays 100% synced with pack-time `enrich_txg_texspace_attributes` aliases!
                let mut attr_norms: Vec<String> = Vec::with_capacity(hdr.attr_count as usize);
                for af in &sr.attr_fences {
                    f.seek(SeekFrom::Start(af.block.offset))?;
                    let mut cbuf = vec![0u8; af.block.comp_len as usize];
                    f.read_exact(&mut cbuf)?;
                    let rbuf = texspace_txg::codec::decompress_block(
                        &cbuf,
                        hdr.compression,
                        af.block.raw_len as usize,
                    )?;
                    for row in texspace_txg::v4::decode_attr_block(&rbuf, data_base)? {
                        attr_norms.push(row.norm);
                    }
                }

                let conn = Connection::open_with_flags(core_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .with_context(|| format!("opening {}", core_path.display()))?;
                let (min_lat, min_lon, max_lat, max_lon) = read_shard_bbox(&conn, &[]);
                let center_lat = 0.5 * (min_lat + max_lat);
                let center_lon = 0.5 * (min_lon + max_lon);

                let mut primary_admins: Vec<RouterAdminRow> = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT layer, name, lat, lon, popularity FROM entities
                         WHERE (layer IN (0, 1, 2, 3, 4, 5, 6) AND popularity >= 0.48)
                            OR (layer = 8 AND popularity >= 0.55)
                            OR (layer = 10 AND popularity >= 0.65)",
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
                let (shard_postal_proms, _typo_pcs) =
                    collect_shard_postal_prominence_from_conn(&conn)?;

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
                {
                    let mut pmap = postal_prom_shared.lock().unwrap();
                    for (norm, q8) in shard_postal_proms {
                        pmap.entry(norm).or_default().push((sid_u16, q8));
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
    let postal_prom_map = postal_prom_shared.into_inner().unwrap();
    let router_attrs: Vec<AttrShardRow> = attr_sets
        .into_iter()
        .map(|(attr_norm, shard_set)| {
            let top_shards = attach_postal_top_shards(&attr_norm, &shard_set, &postal_prom_map);
            AttrShardRow {
                attr_norm,
                shard_mask: shard_set.lo,
                shard_set,
                top_shards,
            }
        })
        .collect();
    let codec = *detected_codec.lock().unwrap();
    write_router_txg(
        &out_dir.join("router.txg"),
        catalog,
        router_attrs,
        all_admins,
        codec,
    )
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

/// Pure pack-time TEXSPACE attribute enrichment:
///   1. Canonical route/highway/divided-roadway, zero-padded ordinal, directional-swap,
///      Romance-article, and transit-station aliases (`pack_entity_aliases`).
///   2. Pure geometric collinear corridor linking (`>= 70%` of street B's addresses within `50 m`
///      of street A's polyline with `>= 45 m` longitudinal spread -> attach B to A's `ATTR`).
///   3. Local sparse suffix-stem cross-indexing (alphabetic stems `len >= 5` within `~5.5 km`).
///
/// Moves alias/corridor resolution out of query-time heuristics and directly into the `.txg`
/// `(ATTR -> S2 Footprint + entity postings)` index where TEXSPACE expects it.
fn enrich_txg_texspace_attributes(
    entities: &[ShardInputEntity],
    addrs: &[ShardInputAddr],
    attrs: &mut Vec<ShardInputAttr>,
) {
    if entities.is_empty() {
        return;
    }

    // 1. Collect each entity's primary S2 posting cell(s) from existing `attrs`, with point fallback.
    let mut entity_cells: HashMap<i64, Vec<u64>> = HashMap::with_capacity(entities.len());
    let mut attr_idx_by_norm: HashMap<String, usize> = HashMap::with_capacity(attrs.len());
    for (idx, a) in attrs.iter().enumerate() {
        attr_idx_by_norm.insert(a.norm.clone(), idx);
        for &(cell, eid) in &a.postings {
            let v = entity_cells.entry(eid).or_default();
            // Retain up to 64 S2 cells per entity (previously truncated at 4!), so long highways
            // and multi-town boulevards (`State Route 7`, `US Hwy 101`, `Avda. Diagonal`) preserve
            // S2 overlap inside every town/postcode along their full corridor for pack-time aliases!
            if v.len() < 64 && !v.contains(&cell) {
                v.push(cell);
            }
        }
    }
    for e in entities {
        entity_cells.entry(e.orig_entity_id).or_insert_with(|| {
            cover_point(e.lat, e.lon, 50.0, 1).cells().to_vec()
        });
    }

    // Pending `(attr_norm -> Vec<(cell, eid)>)` additions merged in one clean pass at the end.
    let mut pending: HashMap<String, Vec<(u64, i64)>> = HashMap::new();
    let mut add_entity_to_attr = |norm: String, eid: i64| {
        if norm.len() < 2 {
            return;
        }
        if let Some(cells) = entity_cells.get(&eid) {
            let dst = pending.entry(norm).or_default();
            for &c in cells {
                dst.push((c, eid));
            }
        }
    };

    // 2. Pack-time canonical entity aliases (routes, highways, zero-padded ordinals, transit stations,
    //    Slavic/Baltic affixes) across primary names AND existing `alt_name`/`ref` attributes.
    let mut ent_norm_by_idx: Vec<String> = Vec::with_capacity(entities.len());
    let mut ent_layer_by_id: HashMap<i64, u8> = HashMap::with_capacity(entities.len());
    let mut street_alt_norms: HashMap<i64, Vec<String>> = HashMap::new();
    for e in entities {
        ent_layer_by_id.insert(e.orig_entity_id, e.layer);
        let norm = normalize_attribute(&e.name);
        if matches!(e.layer, 5 | 6 | 8..=12) && norm.len() >= 2 {
            // Ensure current tokenizer canonical norm is always indexed across all entity cells.
            add_entity_to_attr(norm.clone(), e.orig_entity_id);
            for alias in pack_entity_aliases(e.layer, &norm) {
                add_entity_to_attr(alias, e.orig_entity_id);
            }
            if matches!(e.layer, 10 | 11) {
                if let Some(stripped) = strip_raw_venue_branch(&e.name) {
                    if stripped != norm {
                        add_entity_to_attr(stripped.clone(), e.orig_entity_id);
                        for alias in pack_entity_aliases(e.layer, &stripped) {
                            add_entity_to_attr(alias, e.orig_entity_id);
                        }
                    }
                }
                if let Some(no_paren) = texspace_text::strip_parentheticals(&e.name) {
                    let pn = normalize_attribute(&no_paren);
                    if pn != norm
                        && pn.chars().count() >= 6
                        && pn.contains(' ')
                        && !texspace_text::is_junk_attribute(&pn)
                    {
                        add_entity_to_attr(pn, e.orig_entity_id);
                    }
                }
                if e.layer == 11 && e.popularity >= 0.48 {
                    if let Some(rest) = norm.strip_prefix("the ") {
                        if rest.chars().count() >= 4 && !texspace_text::is_junk_attribute(rest) {
                            add_entity_to_attr(rest.to_string(), e.orig_entity_id);
                        }
                    }
                    if let Some(stem) = strip_trailing_venue_category_words(&norm) {
                        add_entity_to_attr(stem, e.orig_entity_id);
                    }
                }
            }
        }
        ent_norm_by_idx.push(norm);
    }
    for a in attrs.iter() {
        if a.norm.len() < 2 {
            continue;
        }
        for &(_, eid) in &a.postings {
            let Some(&layer) = ent_layer_by_id.get(&eid) else {
                continue;
            };
            if matches!(layer, 5 | 6 | 8..=12) {
                for alias in pack_entity_aliases(layer, &a.norm) {
                    add_entity_to_attr(alias, eid);
                }
                if layer == 9 {
                    let v = street_alt_norms.entry(eid).or_default();
                    if v.len() < 4 && !v.contains(&a.norm) {
                        v.push(a.norm.clone());
                    }
                }
            }
        }
    }

    // 3. Index attached addresses/parcels by street entity ID for geometric corridor & suffix linking.
    let mut addrs_by_street: HashMap<i64, Vec<(f64, f64)>> = HashMap::new();
    for a in addrs {
        addrs_by_street
            .entry(a.orig_street_id)
            .or_default()
            .push((a.lat, a.lon));
    }

    // 4. Geometric collinear corridor linking (`layer == 9` streets).
    //    Uses a 0.002° (~220 m) spatial grid for candidate generation and Euclidean corridor geometry:
    //      - Half-width <= 42 m stays strictly narrower than parallel city-grid blocks (>= 60 m).
    //      - Longitudinal span >= 50 m (for >= 70% full-street alignment) or >= 120 m inside <= 35 m
    //        (for named sub-sections of longer corridors) is geometrically impossible for
    //        perpendicular cross-streets (max chord across +-35 m band = 70 m).
    const GRID_STEP: f64 = 0.002; // ~222 m
    let mut addr_grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
    let mut street_dirs: Vec<Option<&'static str>> = vec![None; entities.len()];
    for (idx, e) in entities.iter().enumerate() {
        if e.layer != 9 {
            continue;
        }
        street_dirs[idx] = extract_street_directional(&ent_norm_by_idx[idx]);
        let Some(pts) = addrs_by_street.get(&e.orig_entity_id) else {
            continue;
        };
        if pts.len() < 2 {
            continue;
        }
        let step = (pts.len() / 16).max(1);
        let mut seen_cells: HashSet<(i32, i32)> = HashSet::new();
        for &(la, lo) in pts.iter().step_by(step).take(16) {
            let key = ((la / GRID_STEP).floor() as i32, (lo / GRID_STEP).floor() as i32);
            if seen_cells.insert(key) {
                addr_grid.entry(key).or_default().push(idx);
            }
        }
    }

    for (a_idx, a_ent) in entities.iter().enumerate() {
        if a_ent.layer != 9 {
            continue;
        }
        let a_norm = &ent_norm_by_idx[a_idx];
        if a_norm.len() < 2 {
            continue;
        }
        let Some(geom) = a_ent.geometry.as_ref() else {
            continue;
        };
        let polys = extract_simplified_polylines(geom);
        if polys.is_empty() || polyline_total_len_m(&polys) < 40.0 {
            continue;
        }
        let a_dir = street_dirs[a_idx];

        // Collect candidate address-bearing streets touching the 3x3 grid around A's polyline.
        let mut cand_indices: Vec<usize> = Vec::new();
        let mut seen_cands: HashSet<usize> = HashSet::new();
        let mut probes = 0usize;
        'probe: for poly in &polys {
            let step = (poly.len() / 12).max(1);
            for &(la, lo) in poly.iter().step_by(step) {
                let gx = (la / GRID_STEP).floor() as i32;
                let gy = (lo / GRID_STEP).floor() as i32;
                for dx in -1..=1 {
                    for dy in -1..=1 {
                        if let Some(bucket) = addr_grid.get(&(gx + dx, gy + dy)) {
                            for &b_idx in bucket {
                                if b_idx != a_idx && seen_cands.insert(b_idx) {
                                    cand_indices.push(b_idx);
                                }
                            }
                        }
                    }
                }
                probes += 1;
                if probes >= 32 {
                    break 'probe;
                }
            }
        }

        let mut linked_count = 0usize;
        for b_idx in cand_indices {
            if linked_count >= 3 {
                break;
            }
            let b_norm = &ent_norm_by_idx[b_idx];
            if b_norm == a_norm {
                continue;
            }
            if let (Some(ad), Some(bd)) = (a_dir, street_dirs[b_idx]) {
                if are_opposite_directionals(ad, bd) {
                    continue;
                }
            }
            let b_eid = entities[b_idx].orig_entity_id;
            let Some(pts) = addrs_by_street.get(&b_eid) else {
                continue;
            };
            let step = (pts.len() / 20).max(1);
            let mut sampled = 0usize;
            let mut aligned_42 = 0usize;
            let mut aligned_35 = 0usize;
            let (mut min_la42, mut max_la42) = (90.0_f64, -90.0_f64);
            let (mut min_lo42, mut max_lo42) = (180.0_f64, -180.0_f64);
            let (mut min_la35, mut max_la35) = (90.0_f64, -90.0_f64);
            let (mut min_lo35, mut max_lo35) = (180.0_f64, -180.0_f64);
            for &(la, lo) in pts.iter().step_by(step).take(20) {
                sampled += 1;
                let d = point_dist_to_polylines_m(&polys, (la, lo));
                if d <= 52.0 {
                    aligned_42 += 1;
                    min_la42 = min_la42.min(la);
                    max_la42 = max_la42.max(la);
                    min_lo42 = min_lo42.min(lo);
                    max_lo42 = max_lo42.max(lo);
                }
                if d <= 38.0 {
                    aligned_35 += 1;
                    min_la35 = min_la35.min(la);
                    max_la35 = max_la35.max(la);
                    min_lo35 = min_lo35.min(lo);
                    max_lo35 = max_lo35.max(lo);
                }
            }
            if sampled < 2 {
                continue;
            }
            let full_corridor = aligned_42 * 20 >= sampled * 13
                && (haversine_meters(min_la42, min_lo42, max_la42, max_lo42) >= 50.0
                    || (aligned_42 == sampled && sampled >= 3));
            let sub_corridor = aligned_35 >= 4
                && haversine_meters(min_la35, min_lo35, max_la35, max_lo35) >= 120.0;
            if !full_corridor && !sub_corridor {
                continue;
            }
            // Physically collinear corridor verified: attach B directly to A's attribute(s)!
            add_entity_to_attr(a_norm.clone(), b_eid);
            for alias in pack_entity_aliases(9, a_norm) {
                add_entity_to_attr(alias, b_eid);
            }
            if let Some(alts) = street_alt_norms.get(&a_ent.orig_entity_id) {
                for alt in alts {
                    if alt != a_norm {
                        add_entity_to_attr(alt.clone(), b_eid);
                    }
                }
            }
            linked_count += 1;
        }
    }

    // 5. Sparse suffix-stem cross-indexing (`layer == 9`, alphabetic stems `>= 5` chars within ~5.5 km).
    let mut stem_buckets: HashMap<(i32, i32, String), Vec<usize>> = HashMap::new();
    for (idx, e) in entities.iter().enumerate() {
        if e.layer != 9 {
            continue;
        }
        let norm = &ent_norm_by_idx[idx];
        if let Some(stem) = strip_street_suffix(norm) {
            if stem.len() >= 5 && !stem.bytes().any(|b| b.is_ascii_digit()) {
                let key = (
                    (e.lat / 0.05).floor() as i32,
                    (e.lon / 0.05).floor() as i32,
                    stem,
                );
                stem_buckets.entry(key).or_default().push(idx);
            }
        }
    }
    for bucket in stem_buckets.into_values() {
        if bucket.len() < 2 || bucket.len() > 24 {
            continue;
        }
        for &a_idx in &bucket {
            let a_eid = entities[a_idx].orig_entity_id;
            let a_addr_cnt = addrs_by_street.get(&a_eid).map_or(0, Vec::len);
            if a_addr_cnt >= 5 {
                continue;
            }
            let a_norm = &ent_norm_by_idx[a_idx];
            let a_dir = street_dirs[a_idx];
            let mut linked = 0usize;
            for &b_idx in &bucket {
                if linked >= 2 || b_idx == a_idx || ent_norm_by_idx[b_idx] == *a_norm {
                    continue;
                }
                let b_eid = entities[b_idx].orig_entity_id;
                if addrs_by_street.get(&b_eid).map_or(0, Vec::len) < 5 {
                    continue;
                }
                if let (Some(ad), Some(bd)) = (a_dir, street_dirs[b_idx]) {
                    if are_opposite_directionals(ad, bd) {
                        continue;
                    }
                }
                if haversine_meters(
                    entities[a_idx].lat,
                    entities[a_idx].lon,
                    entities[b_idx].lat,
                    entities[b_idx].lon,
                ) <= 5_500.0
                {
                    add_entity_to_attr(a_norm.clone(), b_eid);
                    linked += 1;
                }
            }
        }
    }

    // 6. Merge all pending pack-time postings & union S2 footprints cleanly into `attrs`.
    let n_ents = entities.len() as f64;
    for (norm, mut new_postings) in pending {
        if new_postings.is_empty() {
            continue;
        }
        new_postings.sort_unstable();
        new_postings.dedup();
        let new_cells: Vec<u64> = new_postings.iter().map(|&(c, _)| c).collect();
        let mut new_fp = S2Footprint::from_raw_cells(new_cells);
        new_fp.coarsen_to_max_cells(48);

        if let Some(&idx) = attr_idx_by_norm.get(&norm) {
            let existing = &mut attrs[idx];
            existing.postings.extend(new_postings);
            existing.postings.sort_unstable();
            existing.postings.dedup();
            let mut merged_fp = existing.footprint.union(&new_fp);
            merged_fp.coarsen_to_max_cells(48);
            existing.footprint = merged_fp;
        } else {
            let mut uniq_eids: Vec<i64> = new_postings.iter().map(|&(_, eid)| eid).collect();
            uniq_eids.sort_unstable();
            uniq_eids.dedup();
            let idf = ((n_ents + 1.0) / (uniq_eids.len() as f64 + 1.0))
                .ln()
                .max(0.5);
            let idx = attrs.len();
            attr_idx_by_norm.insert(norm.clone(), idx);
            attrs.push(ShardInputAttr {
                norm,
                idf,
                footprint: new_fp,
                postings: new_postings,
            });
        }
    }
}

fn extract_simplified_polylines(geom: &Geometry<f64>) -> Vec<Vec<(f64, f64)>> {
    let mut out = Vec::new();
    let mut push_ls = |ls: &geo::LineString<f64>| {
        let n = ls.0.len();
        if n < 2 {
            return;
        }
        let step = (n / 48).max(1);
        let mut pts: Vec<(f64, f64)> = ls.0.iter().step_by(step).map(|c| (c.y, c.x)).collect();
        let last = ls.0[n - 1];
        if pts.last().copied() != Some((last.y, last.x)) {
            pts.push((last.y, last.x));
        }
        if pts.len() >= 2 {
            out.push(pts);
        }
    };
    match geom {
        Geometry::LineString(ls) => push_ls(ls),
        Geometry::MultiLineString(mls) => {
            for ls in &mls.0 {
                push_ls(ls);
            }
        }
        _ => {}
    }
    out
}

fn polyline_total_len_m(polys: &[Vec<(f64, f64)>]) -> f64 {
    let mut total = 0.0;
    for poly in polys {
        for w in poly.windows(2) {
            total += haversine_meters(w[0].0, w[0].1, w[1].0, w[1].1);
        }
    }
    total
}

fn point_dist_to_polylines_m(polys: &[Vec<(f64, f64)>], pt: (f64, f64)) -> f64 {
    let cos_lat = pt.0.to_radians().cos().abs().max(0.2);
    let mut best = f64::MAX;
    for poly in polys {
        for w in poly.windows(2) {
            let a = w[0];
            let b = w[1];
            let dx = (b.1 - a.1) * cos_lat;
            let dy = b.0 - a.0;
            let denom = dx * dx + dy * dy;
            let t = if denom > 1e-18 {
                (((pt.1 - a.1) * cos_lat * dx + (pt.0 - a.0) * dy) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let cla = a.0 + t * (b.0 - a.0);
            let clo = a.1 + t * (b.1 - a.1);
            let d = haversine_meters(pt.0, pt.1, cla, clo);
            if d < best {
                best = d;
            }
        }
    }
    best
}

/// Strip raw branch/store qualifiers (`" - Midtown"`, `" (Downtown)"`, `" #02418"`) BEFORE
/// normalization so `"Shake Shack - Madison Square Park"` indexes under `"shake shack"` too.
fn strip_raw_venue_branch(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for sep in [" - ", " \u{2013} ", " \u{2014} ", " (", " #", " @ "] {
        if let Some(pos) = s.find(sep) {
            if pos >= 3 {
                s = s[..pos].trim();
            }
        }
    }
    let norm = normalize_attribute(s);
    if norm.len() >= 3 && !texspace_text::is_junk_attribute(&norm) {
        Some(norm)
    } else {
        None
    }
}

fn is_excluded_commercial_cat(c: &str) -> bool {
    const EXCL: &[&str] = &[
        "dental", "medical_spa", "gas_station", "atm", "parking", "car_park", "rv_park",
        "trailer_park", "mobile_home", "industrial_park", "business_park", "office_park",
        "storage", "salon", "beauty", "barber", "lawyer", "attorney", "legal", "account",
        "insurance", "real_estate", "contractor", "plumber", "electrician", "roofing", "hvac",
        "landscap", "cleaning", "laundry", "dry_clean", "chiropract", "optometr", "veterinar",
        "funeral", "cemetery", "self_storage", "car_wash", "towing", "auto_repair",
        "automotive_repair", "tire", "oil_change", "airport", "airline",
    ];
    EXCL.iter().any(|k| c.contains(k))
}

fn is_kept_civic_cat(c: &str) -> bool {
    const CIVIC: &[&str] = &[
        "library", "museum", "city_hall", "town_hall", "courthouse", "hospital", "medical_center",
        "clinic", "theater", "theatre", "cinema", "movie_theater", "opera", "concert_hall",
        "performing_arts", "art_gallery", "cultural", "auditorium", "amphitheater",
        "stadium", "arena", "sports_complex", "sports_field", "athletic_field", "recreation",
        "swimming_pool", "tennis_court", "playground", "public_park", "national_park",
        "state_park", "city_park", "park", "botanical_garden", "garden", "arboretum", "zoo",
        "aquarium", "beach", "trail", "nature_reserve", "picnic", "fountain", "plaza", "square",
        "post_office", "police", "fire_station", "university", "college", "school", "academy",
        "community", "convention_center", "exhibition", "train_station", "railway_station",
        "subway_station", "metro_station", "light_rail", "bus_station", "ferry_terminal",
        "station", "terminal", "cathedral", "church", "basilica", "chapel", "abbey", "mosque",
        "temple", "shrine", "synagogue", "place_of_worship", "monument", "memorial", "castle",
        "palace", "fort", "landmark", "historic", "attraction", "sightseeing", "lighthouse",
        "observatory", "planetarium",
        "pier", "marina", "harbor", "civic_center", "public_building", "government", "embassy",
        "consulate", "capitol", "parliament",
    ];
    CIVIC.iter().any(|k| c.contains(k))
}

fn is_kept_commercial_cat(c: &str) -> bool {
    const KEEP: &[&str] = &[
        "restaurant", "pizzeria", "pizza", "deli", "bakery", "bar", "pub", "tavern", "lounge",
        "taproom", "brewery", "distillery", "winery", "diner", "bistro", "brasserie", "cafe",
        "coffee", "ice_cream", "gelato", "donut", "tea_room", "tea_house", "tea_shop", "pastry",
        "patisserie", "ramen", "sushi", "steak", "barbecue", "bbq", "seafood", "tapas", "noodle",
        "taco", "taqueria", "cantina", "trattoria", "osteria", "burger", "sandwich", "chicken",
        "wing", "bagel", "juice", "smoothie", "dessert", "chocolate", "candy", "fast_food",
        "food", "eatery", "kitchen", "grill", "butcher", "clothing", "apparel", "shoe",
        "footwear", "furniture", "home_goods", "sporting_goods", "outdoor", "toy", "gift",
        "flower", "florist", "jewelry", "watch", "liquor", "wine_shop", "beer", "pet_store",
        "pet_supply", "auto_parts", "auto_dealer", "office_supply", "stationery", "music_store",
        "record_store", "craft", "fabric", "hobby", "garden_center", "nursery", "farmers_market",
        "public_market", "market", "mall", "shopping", "gym", "fitness", "yoga", "pilates",
        "spa", "wellness", "bowling", "golf", "amusement", "theme_park", "water_park", "arcade",
        "casino", "nightclub", "nightlife", "live_music", "music_venue", "jazz_club", "comedy",
        "karaoke", "escape_room",
        "movie", "event", "banquet", "arts_and_entertainment", "entertainment", "social_club", "bank",
        "credit_union", "hotel", "motel", "hostel", "inn", "lodge", "guest_house", "campground",
        "resort", "bed_and_breakfast", "retail", "outlet", "boutique", "vintage", "thrift",
        "antique", "pharmacy", "supermarket", "grocery", "convenience", "department_store",
        "discount_store", "hypermarket", "wholesale", "bookstore", "book_store", "hardware",
        "electronics", "mobile_phone", "computer", "camera", "eyewear", "cosmetic", "perfume",
        "luggage", "bicycle", "car_rental", "shipping", "courier",
    ];
    KEEP.iter().any(|k| c.contains(k))
}

fn strip_trailing_venue_category_words(norm: &str) -> Option<String> {
    const SUFFIXES: &[&str] = &[
        "restaurant", "restaurants", "pizzeria", "pizza", "cafe", "coffee", "bakery", "bar",
        "grill", "pub", "bistro", "kitchen", "diner", "deli", "delicatessen", "market", "store",
        "shop", "pharmacy", "hotel", "lodge", "lounge", "tavern", "brewery", "winery", "roasters",
        "roastery", "eatery", "house", "club", "playground", "park", "planning", "events",
        "catering", "express", "inc", "llc", "co",
    ];
    let mut words: Vec<&str> = norm.split_whitespace().collect();
    let orig_len = words.len();
    let mut stripped = 0usize;
    while words.len() >= 2 && stripped < 2 {
        if let Some(&last) = words.last() {
            if SUFFIXES.contains(&last) {
                words.pop();
                stripped += 1;
                continue;
            }
        }
        break;
    }
    if words.len() == orig_len {
        return None;
    }
    let stem = words.join(" ");
    let ok_len = (words.len() >= 2 && stem.chars().count() >= 6)
        || (words.len() == 1 && stem.chars().count() >= 5 && !SUFFIXES.contains(&stem.as_str()));
    if ok_len && !texspace_text::is_stopword(&stem) && !texspace_text::is_junk_attribute(&stem) {
        Some(stem)
    } else {
        None
    }
}

/// Stream clean high-confidence commercial venues from local staged `places.tsv` alongside
/// `shards/<shard>/core.db`, deduplicating against existing entities at 100 m grid resolution
/// and clamping popularity `<= 0.56` to preserve zero-hallucination unmatchable FPR guarantees.
fn merge_staged_commercial_venues(
    core_db: &Path,
    shard_id: &str,
    bbox: (f64, f64, f64, f64),
    entities: &mut Vec<ShardInputEntity>,
    attrs: &mut Vec<ShardInputAttr>,
) -> Result<()> {
    let Some(global_root) = core_db.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
    else {
        return Ok(());
    };
    let places_tsv = global_root.join("staging").join(shard_id).join("places.tsv");
    if !places_tsv.exists() {
        return Ok(());
    }
    let (min_lat, min_lon, max_lat, max_lon) = bbox;
    let mut existing: HashSet<(String, i32, i32)> = HashSet::with_capacity(entities.len() / 2);
    let mut next_eid: i64 = 1;
    for e in entities.iter() {
        if e.orig_entity_id >= next_eid {
            next_eid = e.orig_entity_id + 1;
        }
        if e.layer >= 8 {
            let norm = normalize_attribute(&e.name);
            if !norm.is_empty() {
                existing.insert((
                    norm,
                    (e.lat * 1000.0).round() as i32,
                    (e.lon * 1000.0).round() as i32,
                ));
            }
        }
    }
    let mut attr_idx: HashMap<String, usize> = HashMap::with_capacity(attrs.len());
    for (idx, a) in attrs.iter().enumerate() {
        attr_idx.insert(a.norm.clone(), idx);
    }

    let file = std::fs::File::open(&places_tsv)
        .with_context(|| format!("opening staged places {}", places_tsv.display()))?;
    let reader = std::io::BufReader::with_capacity(256 * 1024, file);
    use std::io::BufRead;
    let mut lines = reader.lines();
    let _ = lines.next(); // header

    let mut pending_postings: HashMap<String, Vec<(u64, i64)>> = HashMap::new();
    let mut added_count = 0usize;
    for line in lines {
        let Ok(line) = line else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        let mut cols = line.split('\t');
        let _oid = cols.next();
        let Some(name_raw) = cols.next() else { continue };
        let Some(cat_raw) = cols.next() else { continue };
        let Some(conf_raw) = cols.next() else { continue };
        let Some(lat_raw) = cols.next() else { continue };
        let Some(lon_raw) = cols.next() else { continue };
        let alt_raw = cols.next().unwrap_or("");
        let brand_raw = cols.next().unwrap_or("").trim();

        let name = name_raw.trim();
        if name.len() < 2 || name.chars().count() > 80 {
            continue;
        }
        let Ok(conf) = conf_raw.trim().parse::<f64>() else {
            continue;
        };
        let cat = cat_raw.to_ascii_lowercase();
        if is_excluded_commercial_cat(&cat) || name.to_ascii_lowercase().contains("airport") {
            continue;
        }
        let has_brand = !brand_raw.is_empty();
        let is_civic = is_kept_civic_cat(&cat) && conf >= 0.85;
        let is_comm = (has_brand && conf >= 0.78) || (!has_brand && conf >= 0.85 && is_kept_commercial_cat(&cat));
        if !is_civic && !is_comm {
            continue;
        }
        let (Ok(lat), Ok(lon)) = (lat_raw.trim().parse::<f64>(), lon_raw.trim().parse::<f64>())
        else {
            continue;
        };
        if !lat.is_finite()
            || !lon.is_finite()
            || lat < min_lat - 0.05
            || lat > max_lat + 0.05
            || lon < min_lon - 0.05
            || lon > max_lon + 0.05
        {
            continue;
        }
        let norm = normalize_attribute(name);
        if norm.len() < 2 || texspace_text::is_junk_attribute(&norm) {
            continue;
        }
        let key = (
            norm.clone(),
            (lat * 1000.0).round() as i32,
            (lon * 1000.0).round() as i32,
        );
        if !existing.insert(key) {
            continue;
        }
        let eid = next_eid;
        next_eid += 1;
        // Clamp popularity <= 0.56 to stay strictly inside the ungrounded-Overture FPR guard.
        let popularity = (0.36
            + (conf - 0.78).clamp(0.0, 0.22) * 0.65
            + if has_brand { 0.05 } else { 0.0 })
        .clamp(0.36, 0.56);
        let cell = cover_point(lat, lon, 50.0, 1)
            .cells()
            .first()
            .copied()
            .unwrap_or(0);
        if cell == 0 {
            continue;
        }
        entities.push(ShardInputEntity {
            orig_entity_id: eid,
            layer: if is_civic { 10 } else { 11 }, // LAYER_LANDMARK for civic POIs, LAYER_VENUE for commercial
            source: 5,                             // SOURCE_OVERTURE
            popularity,
            lat,
            lon,
            name: name.to_string(),
            geometry: None,
        });
        added_count += 1;

        let mut forms: Vec<String> = Vec::with_capacity(6);
        forms.push(norm.clone());
        if let Some(stripped) = strip_raw_venue_branch(name) {
            if !forms.contains(&stripped) {
                forms.push(stripped);
            }
        }
        if conf >= 0.88 {
            if let Some(rest) = norm.strip_prefix("the ") {
                if rest.chars().count() >= 4
                    && !texspace_text::is_junk_attribute(rest)
                    && !forms.iter().any(|f| f == rest)
                {
                    forms.push(rest.to_string());
                }
            }
            if let Some(stem) = strip_trailing_venue_category_words(&norm) {
                if !forms.contains(&stem) {
                    forms.push(stem);
                }
            }
        }
        if has_brand {
            let bn = normalize_attribute(brand_raw);
            if bn.len() >= 3 && !texspace_text::is_junk_attribute(&bn) && !forms.contains(&bn) {
                forms.push(bn);
            }
        }
        if !alt_raw.is_empty() {
            for alt in alt_raw.split('|').take(3) {
                let an = normalize_attribute(alt.trim());
                if an.len() >= 3 && !texspace_text::is_junk_attribute(&an) && !forms.contains(&an) {
                    forms.push(an);
                }
            }
        }
        for f in forms {
            pending_postings.entry(f).or_default().push((cell, eid));
        }
    }

    if added_count > 0 {
        let total_ents = (entities.len().max(1)) as f64;
        for (norm, mut posts) in pending_postings {
            posts.sort_unstable();
            posts.dedup();
            if let Some(&idx) = attr_idx.get(&norm) {
                let a = &mut attrs[idx];
                let mut cells: Vec<u64> = a.footprint.cells().to_vec();
                for &(c, _) in &posts {
                    cells.push(c);
                }
                a.postings.append(&mut posts);
                let mut fp = S2Footprint::from_raw_cells(cells);
                fp.coarsen_to_max_cells(48);
                a.footprint = fp;
                let df = a.postings.len().max(1) as f64;
                a.idf = (total_ents / df).ln().max(0.5);
            } else {
                let cells: Vec<u64> = posts.iter().map(|&(c, _)| c).collect();
                let mut footprint = S2Footprint::from_raw_cells(cells);
                footprint.coarsen_to_max_cells(48);
                let df = posts.len().max(1) as f64;
                let idf = (total_ents / df).ln().max(0.5);
                attrs.push(ShardInputAttr {
                    norm,
                    idf,
                    footprint,
                    postings: posts,
                });
            }
        }
    }
    Ok(())
}

/// Stream official street-block range interpolation endpoints (`staging/<shard>/tiger_ranges.tsv`,
/// tab-separated `street_name\thn\tlat\tlon\tpostcode`) and attach them to their nearest matching
/// street entity as `is_range_anchor = true` rows. Real rooftops always take strict precedence
/// during both writer deduplication and query resolution.
fn merge_staged_tiger_ranges(
    core_db: &Path,
    shard_id: &str,
    entities: &[ShardInputEntity],
    attrs: &[ShardInputAttr],
    addrs: &mut Vec<ShardInputAddr>,
) -> Result<()> {
    let Some(global_root) = core_db.parent().and_then(|p| p.parent()).and_then(|p| p.parent())
    else {
        return Ok(());
    };
    let ranges_tsv = global_root.join("staging").join(shard_id).join("tiger_ranges.tsv");
    if !ranges_tsv.exists() {
        return Ok(());
    }
    const CELL_DEG: f64 = 0.05; // ~5.5 km grid bucket; 3x3 neighborhood covers >= 11 km
    let strip_dir_core = |norm: &str| -> Option<String> {
        let toks: Vec<&str> = norm.split_whitespace().collect();
        if toks.len() < 3 {
            return None;
        }
        let is_d = |t: &str| {
            matches!(
                t,
                "n" | "s"
                    | "e"
                    | "w"
                    | "ne"
                    | "nw"
                    | "se"
                    | "sw"
                    | "eb"
                    | "wb"
                    | "nb"
                    | "sb"
                    | "eastbound"
                    | "westbound"
                    | "northbound"
                    | "southbound"
                    | "exd"
                    | "exn"
                    | "ext"
            )
        };
        let start = usize::from(is_d(toks[0]));
        let end = if is_d(toks.last().unwrap()) {
            toks.len() - 1
        } else {
            toks.len()
        };
        if (start > 0 || end < toks.len()) && end.saturating_sub(start) >= 2 {
            Some(toks[start..end].join(" "))
        } else {
            None
        }
    };
    let mut by_name_tile: StreetTileMap = HashMap::new();
    let mut by_core_tile: StreetTileMap = HashMap::new();
    let mut street_coords: HashMap<i64, (f64, f64)> = HashMap::new();
    for e in entities {
        if e.layer != 9 || !e.lat.is_finite() || !e.lon.is_finite() {
            continue;
        }
        street_coords.insert(e.orig_entity_id, (e.lat, e.lon));
        let norm = normalize_attribute(&e.name);
        if norm.is_empty() {
            continue;
        }
        let gx = (e.lat / CELL_DEG).floor() as i32;
        let gy = (e.lon / CELL_DEG).floor() as i32;
        by_name_tile
            .entry((norm.clone(), gx, gy))
            .or_default()
            .push((e.orig_entity_id, e.lat, e.lon));
        if let Some(core) = strip_dir_core(&norm) {
            by_core_tile
                .entry((core, gx, gy))
                .or_default()
                .push((e.orig_entity_id, e.lat, e.lon));
        }
    }
    // Also index street attribute aliases (US Highways `"us 41"`, State Routes `"sr 20"`,
    // alternate boulevard names from Overture `roads.tsv`!) so TIGER highway ranges attach!
    for a in attrs {
        if a.norm.len() < 3 || a.postings.len() > 20_000 {
            continue;
        }
        let mut seen_eid: HashSet<i64> = HashSet::new();
        for &(_, eid) in &a.postings {
            if !seen_eid.insert(eid) {
                continue;
            }
            if let Some(&(ela, elo)) = street_coords.get(&eid) {
                let gx = (ela / CELL_DEG).floor() as i32;
                let gy = (elo / CELL_DEG).floor() as i32;
                let entry = by_name_tile.entry((a.norm.clone(), gx, gy)).or_default();
                if !entry.iter().any(|x| x.0 == eid) {
                    entry.push((eid, ela, elo));
                }
            }
        }
    }
    if by_name_tile.is_empty() {
        return Ok(());
    }
    let find_best = |map: &StreetTileMap,
                     key: &str,
                     lat: f64,
                     lon: f64,
                     max_d_m: f64|
     -> Option<i64> {
        let gx = (lat / CELL_DEG).floor() as i32;
        let gy = (lon / CELL_DEG).floor() as i32;
        let mut best: Option<(f64, i64)> = None;
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(cands) = map.get(&(key.to_string(), gx + dx, gy + dy)) {
                    for &(eid, ela, elo) in cands {
                        let d = haversine_meters(lat, lon, ela, elo);
                        if d <= max_d_m && best.is_none_or(|(bd, _)| d < bd) {
                            best = Some((d, eid));
                        }
                    }
                }
            }
        }
        best.map(|(_, eid)| eid)
    };

    let file = std::fs::File::open(&ranges_tsv)
        .with_context(|| format!("opening staged TIGER ranges {}", ranges_tsv.display()))?;
    let reader = std::io::BufReader::with_capacity(256 * 1024, file);
    use std::io::BufRead;
    for line in reader.lines() {
        let Ok(line) = line else {
            continue;
        };
        if line.is_empty() || line.starts_with("street\t") {
            continue;
        }
        let mut cols = line.split('\t');
        let Some(st_raw) = cols.next() else { continue };
        let Some(hn_raw) = cols.next() else { continue };
        let Some(lat_raw) = cols.next() else { continue };
        let Some(lon_raw) = cols.next() else { continue };
        let pc_raw = cols.next().unwrap_or("").trim();
        let hn = hn_raw.trim();
        if hn.is_empty() || hn.len() > 8 || !hn.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let (Ok(lat), Ok(lon)) = (lat_raw.trim().parse::<f64>(), lon_raw.trim().parse::<f64>())
        else {
            continue;
        };
        if !lat.is_finite() || !lon.is_finite() {
            continue;
        }
        let norm = normalize_attribute(st_raw);
        if norm.is_empty() {
            continue;
        }
        let sid = find_best(&by_name_tile, &norm, lat, lon, 2_500.0)
            .or_else(|| {
                let mut alts = Vec::new();
                texspace_text::query_parse::expand_highway_and_roadway_variants(&norm, &mut alts);
                alts.iter()
                    .find_map(|alt| find_best(&by_name_tile, alt, lat, lon, 2_500.0))
            })
            .or_else(|| {
                strip_dir_core(&norm)
                    .and_then(|core| find_best(&by_core_tile, &core, lat, lon, 800.0))
            });
        if let Some(orig_street_id) = sid {
            addrs.push(ShardInputAddr {
                orig_street_id,
                housenumber: hn.to_string(),
                lat,
                lon,
                postcode: pc_raw.to_string(),
                is_parcel: false,
                is_range_anchor: true,
                apn: String::new(),
                to_hn: 0,
            });
        }
    }
    Ok(())
}
