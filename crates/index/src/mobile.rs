use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use texspace_ingest::Layer;
use texspace_spatial::{
    cell_to_sqlite_i64, haversine_meters, sqlite_i64_to_cell, Footprint, S2Footprint,
};
use texspace_text::{encode_roaring, normalize_attribute, TrigramIndexBuilder};
use tracing::info;

use crate::schema::{create_tables, finalize_build, SCHEMA_VERSION};
use crate::shard::RouterReader;

/// Controls how individual rooftop `addresses` rows are stored inside a mobile pack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileAddressMode {
    /// Keep 100% of exact rooftop address rows inside the pack bounding box.
    Full,
    /// Parity-aware chord-deviation rooftop thinning: keeps all alphanumeric house numbers,
    /// exact even/odd street endpoints, every rooftop deviating >15m from linear interpolation,
    /// and a periodic anchor stride (every 4th house number). Cuts address storage ~55-70%
    /// while preserving ~10-15m rooftop precision.
    #[default]
    Compact,
    /// Omit individual house-number rows (streets, polylines, POIs, postcodes, admins only).
    None,
}

impl fmt::Display for MobileAddressMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full => write!(f, "full"),
            Self::Compact => write!(f, "compact"),
            Self::None => write!(f, "none"),
        }
    }
}

impl FromStr for MobileAddressMode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" | "all" => Ok(Self::Full),
            "compact" | "thin" | "thinned" => Ok(Self::Compact),
            "none" | "strip" => Ok(Self::None),
            other => bail!(
                "invalid mobile address mode '{}': expected one of full, compact, none",
                other
            ),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MetroPackConfig {
    pub pack_id: String,
    /// Target geographic bounding box `(min_lat, min_lon, max_lat, max_lon)`.
    pub bbox: (f64, f64, f64, f64),
    pub address_mode: MobileAddressMode,
    /// Strip `geom_wkb` blobs larger than this byte limit on non-street entities (keeps compact
    /// street polylines for interpolation while removing heavy admin boundary polygons).
    pub max_non_street_geom_bytes: usize,
    /// Maximum S2 cells per attribute footprint in the output mobile pack.
    pub max_attr_cells: usize,
    /// Chord-deviation threshold (meters) used in `MobileAddressMode::Compact`.
    pub compact_max_deviation_m: f64,
    /// Periodic anchor stride used in `MobileAddressMode::Compact`.
    pub compact_anchor_stride: usize,
}

impl Default for MetroPackConfig {
    fn default() -> Self {
        Self {
            pack_id: "custom_metro".to_string(),
            bbox: (-90.0, -180.0, 90.0, 180.0),
            address_mode: MobileAddressMode::Compact,
            max_non_street_geom_bytes: 0,
            max_attr_cells: 256,
            compact_max_deviation_m: 15.0,
            compact_anchor_stride: 4,
        }
    }
}

#[derive(Clone, Debug)]
pub struct WorldBaseConfig {
    /// Minimum popularity for `Locality` entities included in the global base gazetteer.
    pub min_locality_pop: f64,
    /// Minimum popularity for `Landmark` / `Venue` / `Campus` entities included globally.
    pub min_landmark_pop: f64,
    /// Whether to include global `PostalCode` entities (increases size significantly).
    pub include_postcodes: bool,
    /// Maximum S2 cells per attribute footprint in the global base pack.
    pub max_attr_cells: usize,
}

impl Default for WorldBaseConfig {
    fn default() -> Self {
        Self {
            min_locality_pop: 0.56,
            min_landmark_pop: 0.75,
            include_postcodes: false,
            max_attr_cells: 128,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MobilePackReport {
    pub pack_id: String,
    pub pack_kind: String,
    pub source_shards: usize,
    pub entities: usize,
    pub attributes: usize,
    pub trigrams: usize,
    pub attr_entity_cells: usize,
    pub addresses_kept: usize,
    pub addresses_input: usize,
    pub bbox: (f64, f64, f64, f64),
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

#[derive(Clone)]
struct ExtractedEntity {
    new_id: i64,
    source: i64,
    layer: u8,
    source_id: String,
    name: String,
    lat: f64,
    lon: f64,
    popularity: f64,
    parents: Vec<u8>,
    geom_wkb: Vec<u8>,
}

#[derive(Clone)]
struct ExtractedAddress {
    street_entity_id: i64,
    housenumber: String,
    lat: f64,
    lon: f64,
    postcode: String,
}

struct ShardExtract {
    entities: Vec<(i64, ExtractedEntity)>, // (old_entity_id, entity without final new_id)
    addresses: Vec<(i64, String, f64, f64, String)>, // (old_street_eid, hn, lat, lon, postcode)
    attr_cells: Vec<(String, i64, i64)>,   // (attr_norm, signed_cell_id, old_entity_id)
    wof_labels: Vec<(i64, String, String, i64)>,
    admin_attrs: Vec<(String, u8, f64)>,
}

fn apply_mobile_build_pragmas(conn: &Connection) -> Result<()> {
    // Use 4096-byte pages for compact mobile flash storage & minimal mmap working-set footprint.
    conn.execute_batch(
        "
        PRAGMA page_size = 4096;
        PRAGMA journal_mode = OFF;
        PRAGMA synchronous = OFF;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -256000;
        PRAGMA locking_mode = EXCLUSIVE;
        ",
    )?;
    Ok(())
}

fn resolve_source_shards(src: &Path, filter_bbox: Option<(f64, f64, f64, f64)>) -> Result<Vec<PathBuf>> {
    if let Some(router_path) = RouterReader::resolve_router_path(src) {
        let router = RouterReader::open(&router_path)?;
        let mut paths = Vec::new();
        for sd in router.shards() {
            if let Some((min_la, min_lo, max_la, max_lo)) = filter_bbox {
                if sd.max_lat < min_la
                    || sd.min_lat > max_la
                    || sd.max_lon < min_lo
                    || sd.min_lon > max_lo
                {
                    continue;
                }
            }
            if sd.core_path.exists() {
                paths.push(sd.core_path.clone());
            }
        }
        if paths.is_empty() {
            bail!(
                "no shards in {} overlap requested bounding box {:?}",
                src.display(),
                filter_bbox
            );
        }
        Ok(paths)
    } else if src.is_file() {
        Ok(vec![src.to_path_buf()])
    } else {
        bail!(
            "source path {} is neither a SQLite core.db nor a partitioned directory with router.db",
            src.display()
        );
    }
}

/// Parity-aware rooftop thinning along a single street.
/// Keeps:
///   - All alphanumeric / non-integer house numbers (e.g. `221B`, `10A`)
///   - First & last numeric house number per parity (even / odd)
///   - Every periodic `anchor_stride`-th house number per parity
///   - Any house number whose actual coordinate deviates > `max_deviation_m` from linear
///     interpolation between the previously retained anchor and the next anchor!
pub fn compact_street_addresses(
    rows: &[(String, f64, f64, String)],
    max_deviation_m: f64,
    anchor_stride: usize,
) -> Vec<(String, f64, f64, String)> {
    let stride = anchor_stride.max(2);
    if rows.len() <= 4 {
        return rows.to_vec();
    }

    let mut non_numeric = Vec::new();
    let mut even: Vec<(i64, usize)> = Vec::new();
    let mut odd: Vec<(i64, usize)> = Vec::new();

    for (idx, (hn, _, _, _)) in rows.iter().enumerate() {
        if let Ok(num) = hn.parse::<i64>() {
            if num >= 0 {
                if num % 2 == 0 {
                    even.push((num, idx));
                } else {
                    odd.push((num, idx));
                }
                continue;
            }
        }
        non_numeric.push(idx);
    }

    let mut keep_indices = non_numeric;
    for parity_group in [&mut even, &mut odd] {
        parity_group.sort_unstable_by_key(|&(n, _)| n);
        let len = parity_group.len();
        if len <= 2 {
            keep_indices.extend(parity_group.iter().map(|&(_, idx)| idx));
            continue;
        }
        // Always keep first endpoint
        let mut last_kept_pos = 0usize;
        keep_indices.push(parity_group[0].1);

        let mut i = 1usize;
        while i + 1 < len {
            let (n0, i0) = parity_group[last_kept_pos];
            let (nm, im) = parity_group[i];
            // Look ahead to the next candidate anchor (up to stride away or end of street)
            let next_pos = (last_kept_pos + stride).min(len - 1);
            let (n1, i1) = parity_group[next_pos];

            let mut keep_this = false;
            if i == next_pos {
                keep_this = true;
            } else if n1 > n0 {
                let t = ((nm - n0) as f64 / (n1 - n0) as f64).clamp(0.0, 1.0);
                let pred_lat = rows[i0].1 + t * (rows[i1].1 - rows[i0].1);
                let pred_lon = rows[i0].2 + t * (rows[i1].2 - rows[i0].2);
                let err_m = haversine_meters(rows[im].1, rows[im].2, pred_lat, pred_lon);
                if err_m > max_deviation_m {
                    keep_this = true;
                }
            }
            if keep_this {
                keep_indices.push(im);
                last_kept_pos = i;
            }
            i += 1;
        }
        // Always keep last endpoint
        keep_indices.push(parity_group[len - 1].1);
    }

    keep_indices.sort_unstable();
    keep_indices.dedup();
    keep_indices.into_iter().map(|i| rows[i].clone()).collect()
}

/// Extract a self-contained mobile metro/city offline pack for an arbitrary geographic bounding box
/// directly from an existing shard (`core.db`) or multi-shard planet directory (`data/global`).
pub fn build_metro_pack(
    src_path: &Path,
    out_path: &Path,
    cfg: &MetroPackConfig,
) -> Result<MobilePackReport> {
    let t0 = Instant::now();
    let (min_lat, min_lon, max_lat, max_lon) = cfg.bbox;
    if min_lat >= max_lat || min_lon >= max_lon {
        bail!("invalid metro bbox: {:?}", cfg.bbox);
    }

    let shard_paths = resolve_source_shards(src_path, Some(cfg.bbox))?;
    info!(
        pack_id = %cfg.pack_id,
        shards = shard_paths.len(),
        address_mode = %cfg.address_mode,
        "extracting mobile metro pack"
    );

    // Slightly expanded margin for regional/county admin entities so parent context stays rich.
    let admin_min_lat = min_lat - 1.25;
    let admin_max_lat = max_lat + 1.25;
    let admin_min_lon = min_lon - 1.50;
    let admin_max_lon = max_lon + 1.50;

    let extracts: Vec<ShardExtract> = shard_paths
        .par_iter()
        .map(|sp| {
            extract_metro_from_shard(
                sp,
                (min_lat, min_lon, max_lat, max_lon),
                (admin_min_lat, admin_min_lon, admin_max_lat, admin_max_lon),
                cfg.address_mode,
                cfg.max_non_street_geom_bytes,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    write_mobile_pack(
        out_path,
        &cfg.pack_id,
        "mobile_metro",
        &shard_paths,
        extracts,
        cfg.address_mode,
        cfg.compact_max_deviation_m,
        cfg.compact_anchor_stride,
        cfg.max_attr_cells,
        Some(cfg.bbox),
        t0,
    )
}

fn extract_metro_from_shard(
    shard_path: &Path,
    bbox: (f64, f64, f64, f64),
    admin_bbox: (f64, f64, f64, f64),
    address_mode: MobileAddressMode,
    max_non_street_geom_bytes: usize,
) -> Result<ShardExtract> {
    let conn = Connection::open_with_flags(
        shard_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening source shard {}", shard_path.display()))?;
    conn.execute_batch("PRAGMA mmap_size = 536870912; PRAGMA query_only = ON;")?;

    let (min_lat, min_lon, max_lat, max_lon) = bbox;
    let (a_min_lat, a_min_lon, a_max_lat, a_max_lon) = admin_bbox;

    // 1. Extract kept entities inside target bbox + surrounding admin hierarchy (Country/Region/County).
    let mut kept_entities: Vec<(i64, ExtractedEntity)> = Vec::new();
    let mut kept_ids: HashSet<i64> = HashSet::new();
    let mut kept_street_ids: HashSet<i64> = HashSet::new();

    {
        let mut stmt = conn.prepare(
            "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb
             FROM entities
             WHERE (lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4)
                OR layer = 0
                OR (layer IN (1, 2) AND lat BETWEEN ?5 AND ?6 AND lon BETWEEN ?7 AND ?8)",
        )?;
        let rows = stmt.query_map(
            params![
                min_lat, max_lat, min_lon, max_lon, a_min_lat, a_max_lat, a_min_lon, a_max_lon
            ],
            |r| {
                let eid: i64 = r.get(0)?;
                let source: i64 = r.get(1)?;
                let layer: i64 = r.get(2)?;
                let source_id: String = r.get(3)?;
                let name: String = r.get(4)?;
                let lat: f64 = r.get(5)?;
                let lon: f64 = r.get(6)?;
                let popularity: f64 = r.get(7)?;
                let parents: Vec<u8> = r.get(8)?;
                let mut geom_wkb: Vec<u8> = r.get(9)?;
                let lyr_u8 = layer as u8;
                if lyr_u8 != Layer::Street as u8 && geom_wkb.len() > max_non_street_geom_bytes {
                    geom_wkb.clear();
                }
                Ok((
                    eid,
                    ExtractedEntity {
                        new_id: 0,
                        source,
                        layer: lyr_u8,
                        source_id,
                        name,
                        lat,
                        lon,
                        popularity,
                        parents,
                        geom_wkb,
                    },
                ))
            },
        )?;
        for row in rows {
            let (eid, ent) = row?;
            if ent.layer == Layer::Street as u8 {
                kept_street_ids.insert(eid);
            }
            kept_ids.insert(eid);
            kept_entities.push((eid, ent));
        }
    }

    // 2. Load attr_id -> norm lookup so we can stream attr_entity_cells in a single scan.
    let mut attr_norm_by_id: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT attr_id, norm FROM attributes")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (aid, norm) = row?;
            attr_norm_by_id.insert(aid, norm);
        }
    }

    let mut attr_cells: Vec<(String, i64, i64)> = Vec::new();
    if !kept_ids.is_empty() {
        let mut stmt = conn.prepare("SELECT attr_id, cell_id, entity_id FROM attr_entity_cells")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (aid, cid, eid) = row?;
            if kept_ids.contains(&eid) {
                if let Some(norm) = attr_norm_by_id.get(&aid) {
                    attr_cells.push((norm.clone(), cid, eid));
                }
            }
        }
    }

    // 3. Extract addresses for kept streets (if enabled).
    let mut addresses: Vec<(i64, String, f64, f64, String)> = Vec::new();
    if address_mode != MobileAddressMode::None && !kept_street_ids.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT street_entity_id, housenumber, lat, lon, postcode FROM addresses",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, f64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (sid, hn, lat, lon, pc) = row?;
            if kept_street_ids.contains(&sid)
                && lat >= min_lat
                && lat <= max_lat
                && lon >= min_lon
                && lon <= max_lon
            {
                addresses.push((sid, hn, lat, lon, pc));
            }
        }
    }

    // 4. Copy wof_labels & admin_attrs relevant to kept attributes.
    let mut wof_labels = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT wof_id, name, shortcode, layer FROM wof_labels")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            wof_labels.push(row?);
        }
    }

    let kept_norms: HashSet<&str> = attr_cells.iter().map(|(n, _, _)| n.as_str()).collect();
    let mut admin_attrs = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT norm, layer, pop FROM admin_attrs") {
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u8,
                r.get::<_, f64>(2)?,
            ))
        })?;
        for row in rows {
            let (norm, lyr, pop) = row?;
            if kept_norms.contains(norm.as_str()) {
                admin_attrs.push((norm, lyr, pop));
            }
        }
    }

    Ok(ShardExtract {
        entities: kept_entities,
        addresses,
        attr_cells,
        wof_labels,
        admin_attrs,
    })
}

/// Build a single compact worldwide base gazetteer (`world_base.db`) across all shards containing:
///   - All countries, regions/states, counties
///   - Prominent cities & towns (`Locality` with `popularity >= min_locality_pop`)
///   - All IATA airports & prominent landmarks (`Landmark` / `Venue` / `Campus` with `popularity >= min_landmark_pop`)
///   - Optional global `PostalCode` entities
pub fn build_world_base_pack(
    src_path: &Path,
    out_path: &Path,
    cfg: &WorldBaseConfig,
) -> Result<MobilePackReport> {
    let t0 = Instant::now();
    let shard_paths = resolve_source_shards(src_path, None)?;
    info!(
        shards = shard_paths.len(),
        min_locality_pop = cfg.min_locality_pop,
        min_landmark_pop = cfg.min_landmark_pop,
        include_postcodes = cfg.include_postcodes,
        "building global mobile world_base gazetteer"
    );

    let extracts: Vec<ShardExtract> = shard_paths
        .par_iter()
        .map(|sp| extract_world_base_from_shard(sp, cfg))
        .collect::<Result<Vec<_>>>()?;

    write_mobile_pack(
        out_path,
        "world_base",
        "mobile_world_base",
        &shard_paths,
        extracts,
        MobileAddressMode::None,
        15.0,
        4,
        cfg.max_attr_cells,
        None,
        t0,
    )
}

fn extract_world_base_from_shard(
    shard_path: &Path,
    cfg: &WorldBaseConfig,
) -> Result<ShardExtract> {
    let conn = Connection::open_with_flags(
        shard_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening source shard {}", shard_path.display()))?;
    conn.execute_batch("PRAGMA mmap_size = 536870912; PRAGMA query_only = ON;")?;

    let mut kept_entities: Vec<(i64, ExtractedEntity)> = Vec::new();
    let mut kept_ids: HashSet<i64> = HashSet::new();

    let postcode_clause = if cfg.include_postcodes {
        "OR layer = 7"
    } else {
        ""
    };
    let sql = format!(
        "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity, parents
         FROM entities
         WHERE layer IN (0, 1, 2)
            OR (layer = 3 AND popularity >= ?1)
            OR (layer = 10 AND (popularity >= ?2 OR source_id LIKE 'iata:%'))
            {postcode_clause}"
    );
    {
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![cfg.min_locality_pop, cfg.min_landmark_pop], |r| {
            let eid: i64 = r.get(0)?;
            Ok((
                eid,
                ExtractedEntity {
                    new_id: 0,
                    source: r.get(1)?,
                    layer: r.get::<_, i64>(2)? as u8,
                    source_id: r.get(3)?,
                    name: r.get(4)?,
                    lat: r.get(5)?,
                    lon: r.get(6)?,
                    popularity: r.get(7)?,
                    parents: r.get(8)?,
                    geom_wkb: Vec::new(), // stripped in world_base for ultra-compact mobile footprint
                },
            ))
        })?;
        for row in rows {
            let (eid, ent) = row?;
            kept_ids.insert(eid);
            kept_entities.push((eid, ent));
        }
    }

    let mut attr_norm_by_id: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT attr_id, norm FROM attributes")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (aid, norm) = row?;
            attr_norm_by_id.insert(aid, norm);
        }
    }

    let mut attr_cells: Vec<(String, i64, i64)> = Vec::new();
    if !kept_ids.is_empty() {
        let mut stmt = conn.prepare("SELECT attr_id, cell_id, entity_id FROM attr_entity_cells")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (aid, cid, eid) = row?;
            if kept_ids.contains(&eid) {
                if let Some(norm) = attr_norm_by_id.get(&aid) {
                    attr_cells.push((norm.clone(), cid, eid));
                }
            }
        }
    }

    let mut wof_labels = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT wof_id, name, shortcode, layer FROM wof_labels")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            wof_labels.push(row?);
        }
    }

    let kept_norms: HashSet<&str> = attr_cells.iter().map(|(n, _, _)| n.as_str()).collect();
    let mut admin_attrs = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT norm, layer, pop FROM admin_attrs") {
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u8,
                r.get::<_, f64>(2)?,
            ))
        })?;
        for row in rows {
            let (norm, lyr, pop) = row?;
            if kept_norms.contains(norm.as_str()) {
                admin_attrs.push((norm, lyr, pop));
            }
        }
    }

    Ok(ShardExtract {
        entities: kept_entities,
        addresses: Vec::new(),
        attr_cells,
        wof_labels,
        admin_attrs,
    })
}

#[allow(clippy::too_many_arguments)]
fn write_mobile_pack(
    out_path: &Path,
    pack_id: &str,
    pack_kind: &str,
    shard_paths: &[PathBuf],
    extracts: Vec<ShardExtract>,
    address_mode: MobileAddressMode,
    compact_max_deviation_m: f64,
    compact_anchor_stride: usize,
    max_attr_cells: usize,
    explicit_bbox: Option<(f64, f64, f64, f64)>,
    t0: Instant,
) -> Result<MobilePackReport> {
    if out_path.exists() {
        std::fs::remove_file(out_path)
            .with_context(|| format!("removing existing {}", out_path.display()))?;
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    // 1. Merge & deduplicate entities across source shards (e.g. countries/border admins).
    //    Dedup key for admin/landmark entities: (layer, normalized_name, quantized_lat_10, quantized_lon_10)
    //    or exact source_id when non-empty.
    let mut final_entities: Vec<ExtractedEntity> = Vec::new();
    let mut dedup_key_to_new_id: HashMap<(u8, String, i32, i32), i64> = HashMap::new();
    let mut shard_eid_maps: Vec<HashMap<i64, i64>> = Vec::with_capacity(extracts.len());

    for ext in &extracts {
        let mut map = HashMap::with_capacity(ext.entities.len());
        for (old_eid, ent) in &ext.entities {
            // Deduplicate admin / country / region / locality / landmark overlaps across shard borders
            let should_dedup = !ext.entities.is_empty() && shard_paths.len() > 1 && ent.layer <= 11;
            if should_dedup {
                let key = (
                    ent.layer,
                    normalize_attribute(&ent.name),
                    (ent.lat * 20.0).round() as i32,
                    (ent.lon * 20.0).round() as i32,
                );
                if let Some(&existing_new_id) = dedup_key_to_new_id.get(&key) {
                    // Keep higher popularity record if duplicate exists
                    let cur = &mut final_entities[(existing_new_id - 1) as usize];
                    if ent.popularity > cur.popularity {
                        cur.popularity = ent.popularity;
                        if cur.geom_wkb.is_empty() && !ent.geom_wkb.is_empty() {
                            cur.geom_wkb = ent.geom_wkb.clone();
                        }
                    }
                    map.insert(*old_eid, existing_new_id);
                    continue;
                }
                let new_id = (final_entities.len() + 1) as i64;
                let mut cloned = ent.clone();
                cloned.new_id = new_id;
                final_entities.push(cloned);
                dedup_key_to_new_id.insert(key, new_id);
                map.insert(*old_eid, new_id);
            } else {
                let new_id = (final_entities.len() + 1) as i64;
                let mut cloned = ent.clone();
                cloned.new_id = new_id;
                final_entities.push(cloned);
                map.insert(*old_eid, new_id);
            }
        }
        shard_eid_maps.push(map);
    }

    // 2. Remap & compact addresses per street_entity_id.
    let mut addresses_input = 0usize;
    let mut by_street: HashMap<i64, Vec<(String, f64, f64, String)>> = HashMap::new();
    for (s_idx, ext) in extracts.iter().enumerate() {
        let map = &shard_eid_maps[s_idx];
        addresses_input += ext.addresses.len();
        for (old_sid, hn, lat, lon, pc) in &ext.addresses {
            if let Some(&new_sid) = map.get(old_sid) {
                by_street
                    .entry(new_sid)
                    .or_default()
                    .push((hn.clone(), *lat, *lon, pc.clone()));
            }
        }
    }

    let mut final_addresses: Vec<ExtractedAddress> = Vec::new();
    for (new_sid, mut rows) in by_street {
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        rows.dedup_by(|a, b| a.0 == b.0);
        let kept = match address_mode {
            MobileAddressMode::Full => rows,
            MobileAddressMode::Compact => {
                compact_street_addresses(&rows, compact_max_deviation_m, compact_anchor_stride)
            }
            MobileAddressMode::None => Vec::new(),
        };
        for (hn, lat, lon, pc) in kept {
            final_addresses.push(ExtractedAddress {
                street_entity_id: new_sid,
                housenumber: hn,
                lat,
                lon,
                postcode: pc,
            });
        }
    }
    final_addresses.par_sort_unstable_by(|a, b| {
        a.street_entity_id
            .cmp(&b.street_entity_id)
            .then_with(|| a.housenumber.cmp(&b.housenumber))
    });

    // 3. Merge attr_entity_cells & assign dense attr_ids.
    //    For `mobile_world_base`, coarsen each entity's S2 covering to a compact ancestor cap
    //    (12 cells for countries/regions, 4 for counties, 2 for cities/landmarks). Since
    //    `IndexReader::lookup_entities_for_attr_focus` matches both descendants and coarser
    //    enclosing ancestors, this preserves 100% spatial containment while cutting
    //    `attr_entity_cells` size by ~10x.
    let mut attr_map: HashMap<String, Vec<(i64, i64)>> = HashMap::new(); // norm -> [(signed_cell_id, new_eid)]
    if pack_kind == "mobile_world_base" {
        let mut entity_raw_cells: HashMap<i64, Vec<u64>> = HashMap::new();
        let mut attr_eids: HashMap<String, Vec<i64>> = HashMap::new();
        for (s_idx, ext) in extracts.iter().enumerate() {
            let map = &shard_eid_maps[s_idx];
            for (norm, cid, old_eid) in &ext.attr_cells {
                if let Some(&new_eid) = map.get(old_eid) {
                    entity_raw_cells
                        .entry(new_eid)
                        .or_default()
                        .push(sqlite_i64_to_cell(*cid));
                    attr_eids.entry(norm.clone()).or_default().push(new_eid);
                }
            }
        }
        let coarse_by_eid: HashMap<i64, Vec<i64>> = entity_raw_cells
            .into_par_iter()
            .map(|(new_eid, raw)| {
                let layer = final_entities[(new_eid - 1) as usize].layer;
                let cap = match layer {
                    0 | 1 => 12,
                    2 => 4,
                    _ => 2,
                };
                let mut fp = S2Footprint::from_raw_cells(raw);
                fp.coarsen_to_max_cells(cap);
                let signed: Vec<i64> = fp.cells().iter().map(|&c| cell_to_sqlite_i64(c)).collect();
                (new_eid, signed)
            })
            .collect();

        for (norm, mut eids) in attr_eids {
            eids.sort_unstable();
            eids.dedup();
            let entry = attr_map.entry(norm).or_default();
            for eid in eids {
                if let Some(cells) = coarse_by_eid.get(&eid) {
                    for &cid in cells {
                        entry.push((cid, eid));
                    }
                }
            }
        }
    } else {
        for (s_idx, ext) in extracts.iter().enumerate() {
            let map = &shard_eid_maps[s_idx];
            for (norm, cid, old_eid) in &ext.attr_cells {
                if let Some(&new_eid) = map.get(old_eid) {
                    attr_map
                        .entry(norm.clone())
                        .or_default()
                        .push((*cid, new_eid));
                }
            }
        }
    }

    let mut attr_list: Vec<(String, Vec<(i64, i64)>)> = attr_map.into_iter().collect();
    attr_list.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let total_entities = final_entities.len().max(1) as f64;
    struct BuiltMobileAttr {
        attr_id: u32,
        norm: String,
        idf: f64,
        entity_count: usize,
        footprint: S2Footprint,
        cells: Vec<(i64, i64)>, // sorted deduped (signed_cell_id, new_eid)
    }

    let built_attrs: Vec<BuiltMobileAttr> = attr_list
        .into_par_iter()
        .enumerate()
        .map(|(idx, (norm, mut pairs))| {
            pairs.sort_unstable();
            pairs.dedup();
            let mut raw_cells: Vec<u64> = Vec::with_capacity(pairs.len());
            let mut distinct_eids: HashSet<i64> = HashSet::new();
            for &(cid, eid) in &pairs {
                raw_cells.push(sqlite_i64_to_cell(cid));
                distinct_eids.insert(eid);
            }
            let mut fp = S2Footprint::from_raw_cells(raw_cells);
            fp.coarsen_to_max_cells(max_attr_cells);
            let ec = distinct_eids.len().max(1);
            let idf = ((total_entities + 1.0) / (ec as f64 + 1.0)).ln() + 1.0;
            BuiltMobileAttr {
                attr_id: (idx + 1) as u32,
                norm,
                idf,
                entity_count: ec,
                footprint: fp,
                cells: pairs,
            }
        })
        .collect();

    // Build trigram postings
    let mut trigram_builder = TrigramIndexBuilder::new();
    for a in &built_attrs {
        trigram_builder.insert(a.attr_id, &a.norm);
    }
    let trigram_entries = trigram_builder.into_sorted_entries();

    // Merge wof_labels & admin_attrs
    let mut wof_map: HashMap<i64, (String, String, i64)> = HashMap::new();
    let mut admin_map: HashMap<String, (u8, f64)> = HashMap::new();
    for ext in extracts {
        for (wid, name, sc, lyr) in ext.wof_labels {
            wof_map.entry(wid).or_insert((name, sc, lyr));
        }
        for (norm, lyr, pop) in ext.admin_attrs {
            admin_map
                .entry(norm)
                .and_modify(|cur| {
                    if pop > cur.1 {
                        *cur = (lyr, pop);
                    }
                })
                .or_insert((lyr, pop));
        }
    }

    // Compute final bbox
    let bbox = if let Some(b) = explicit_bbox {
        b
    } else {
        let (mut min_la, mut min_lo, mut max_la, mut max_lo) =
            (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
        for ent in &final_entities {
            min_la = min_la.min(ent.lat);
            min_lo = min_lo.min(ent.lon);
            max_la = max_la.max(ent.lat);
            max_lo = max_lo.max(ent.lon);
        }
        if min_la.is_finite() {
            (min_la, min_lo, max_la, max_lo)
        } else {
            (-90.0, -180.0, 90.0, 180.0)
        }
    };

    // 4. Write mobile SQLite pack inside a single transaction.
    let mut conn = Connection::open(out_path)
        .with_context(|| format!("creating mobile pack {}", out_path.display()))?;
    apply_mobile_build_pragmas(&conn)?;
    create_tables(&conn)?;

    let mut total_cell_rows = 0usize;
    {
        let tx = conn.transaction()?;

        {
            let mut stmt = tx.prepare(
                "INSERT INTO attributes (attr_id, norm, idf, entity_count, cell_count, footprint)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for a in &built_attrs {
                let bytes = a.footprint.to_bytes();
                stmt.execute(params![
                    a.attr_id as i64,
                    &a.norm,
                    a.idf,
                    a.entity_count as i64,
                    a.footprint.cell_count() as i64,
                    bytes,
                ])?;
            }
        }

        {
            let mut stmt =
                tx.prepare("INSERT INTO trigram_postings (gram, postings) VALUES (?1, ?2)")?;
            for (gram, bm) in &trigram_entries {
                stmt.execute(params![*gram as i64, encode_roaring(bm)])?;
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT INTO attr_entity_cells (attr_id, cell_id, entity_id) VALUES (?1, ?2, ?3)",
            )?;
            for a in &built_attrs {
                let aid = a.attr_id as i64;
                for &(cid, eid) in &a.cells {
                    stmt.execute(params![aid, cid, eid])?;
                    total_cell_rows += 1;
                }
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT INTO entities (entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for ent in &final_entities {
                stmt.execute(params![
                    ent.new_id,
                    ent.source,
                    ent.layer as i64,
                    &ent.source_id,
                    &ent.name,
                    ent.lat,
                    ent.lon,
                    ent.popularity,
                    &ent.parents,
                    &ent.geom_wkb,
                ])?;
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT INTO addresses (street_entity_id, housenumber, lat, lon, postcode)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for addr in &final_addresses {
                stmt.execute(params![
                    addr.street_entity_id,
                    &addr.housenumber,
                    addr.lat,
                    addr.lon,
                    &addr.postcode,
                ])?;
            }
        }

        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO wof_labels (wof_id, name, shortcode, layer)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (wid, (name, sc, lyr)) in &wof_map {
                stmt.execute(params![wid, name, sc, lyr])?;
            }
        }

        {
            let mut admin_rows: Vec<(String, u8, f64)> =
                admin_map.into_iter().map(|(k, (l, p))| (k, l, p)).collect();
            admin_rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut stmt =
                tx.prepare("INSERT INTO admin_attrs (norm, layer, pop) VALUES (?1, ?2, ?3)")?;
            for (norm, lyr, pop) in admin_rows {
                stmt.execute(params![norm, lyr as i64, pop])?;
            }
        }

        {
            let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
            let meta_kv = [
                ("schema_version", SCHEMA_VERSION.to_string()),
                ("pack_kind", pack_kind.to_string()),
                ("pack_id", pack_id.to_string()),
                ("address_mode", address_mode.to_string()),
                ("entities", final_entities.len().to_string()),
                ("attributes", built_attrs.len().to_string()),
                ("addresses", final_addresses.len().to_string()),
                ("parcels", "0".to_string()),
                ("min_lat", format!("{:.6}", bbox.0)),
                ("min_lon", format!("{:.6}", bbox.1)),
                ("max_lat", format!("{:.6}", bbox.2)),
                ("max_lon", format!("{:.6}", bbox.3)),
            ];
            for (k, v) in meta_kv {
                stmt.execute(params![k, v])?;
            }
        }

        tx.commit()?;
    }

    finalize_build(&conn)?;
    drop(conn);

    let db_size_bytes = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    let elapsed_secs = t0.elapsed().as_secs_f64();

    Ok(MobilePackReport {
        pack_id: pack_id.to_string(),
        pack_kind: pack_kind.to_string(),
        source_shards: shard_paths.len(),
        entities: final_entities.len(),
        attributes: built_attrs.len(),
        trigrams: trigram_entries.len(),
        attr_entity_cells: total_cell_rows,
        addresses_kept: final_addresses.len(),
        addresses_input,
        bbox,
        db_size_bytes,
        elapsed_secs,
    })
}

#[derive(Clone, Debug)]
pub struct WasmExportEntity {
    pub layer: u8,
    pub lat: f32,
    pub lon: f32,
    pub pop_u8: u8,
    pub name: String,
    pub context: String,
    pub norm: String,
}

#[derive(Clone, Debug)]
pub struct WasmExportAddress {
    pub street_idx: u32,
    pub lat: f32,
    pub lon: f32,
    pub hn: String,
    pub postcode: String,
}

/// Extract compact, deduplicated entities and chord-thinned addresses for a browser `.txw` WASM pack.
pub fn export_wasm_pack_data(
    src_path: &Path,
    bbox: (f64, f64, f64, f64),
    default_context: &str,
    address_mode: MobileAddressMode,
) -> Result<(Vec<WasmExportEntity>, Vec<WasmExportAddress>, usize)> {
    let (min_lat, min_lon, max_lat, max_lon) = bbox;
    if min_lat >= max_lat || min_lon >= max_lon {
        bail!("invalid wasm bbox: {bbox:?}");
    }
    let shard_paths = resolve_source_shards(src_path, Some(bbox))?;

    let mut out_entities: Vec<WasmExportEntity> = Vec::new();
    let mut dedup_map: HashMap<(u8, String, i32, i32), u32> = HashMap::new();
    let mut addrs_by_street: HashMap<u32, Vec<(String, f64, f64, String)>> = HashMap::new();
    let mut addresses_input = 0usize;

    let map_wasm_layer = |lyr: u8| -> Option<u8> {
        match lyr {
            9 => Some(1),      // Street
            11 => Some(2),     // Venue
            10 => Some(3),     // Landmark
            8 => Some(4),      // Campus
            4..=6 => Some(5),  // Macrohood / Neighbourhood / Microhood
            7 => Some(6),      // PostalCode
            3 => Some(7),      // Locality
            1 => Some(8),      // Region
            _ => None,
        }
    };

    for sp in &shard_paths {
        let conn = Connection::open_with_flags(
            sp,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening shard {}", sp.display()))?;
        conn.execute_batch("PRAGMA query_only = ON;")?;

        // Load WOF parent labels for crisp context strings (`"San Francisco, CA"`).
        let mut wof_labels: HashMap<i64, (String, String, i64)> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT wof_id, name, shortcode, layer FROM wof_labels")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (wid, name, sc, lyr) = row?;
                wof_labels.insert(wid, (name, sc, lyr));
            }
        }

        let mut old_to_new: HashMap<i64, u32> = HashMap::new();
        let mut street_old_to_new: HashMap<i64, u32> = HashMap::new();
        {
            let mut stmt = conn.prepare(
                "SELECT entity_id, layer, name, lat, lon, popularity, parents
                 FROM entities
                 WHERE lat BETWEEN ?1 AND ?2
                   AND lon BETWEEN ?3 AND ?4
                   AND layer IN (1, 3, 4, 5, 6, 7, 8, 9, 10, 11)",
            )?;
            let rows = stmt.query_map(params![min_lat, max_lat, min_lon, max_lon], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)? as u8,
                    r.get::<_, String>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, f64>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                ))
            })?;
            for row in rows {
                let (old_id, lyr, name, lat, lon, pop, parents_blob) = row?;
                let Some(w_lyr) = map_wasm_layer(lyr) else {
                    continue;
                };
                // Skip low-signal Overture/micro venues so browser packs stay compact and fast
                if w_lyr == 2 && pop < 0.30 {
                    continue;
                }
                let norm = normalize_attribute(&name);
                if norm.is_empty() {
                    continue;
                }
                // Build compact context from WOF parents (locality + region shortcode)
                let mut ctx_parts: Vec<String> = Vec::new();
                for chunk in parents_blob.chunks_exact(8) {
                    let pid = i64::from_le_bytes(chunk.try_into().unwrap());
                    if let Some((pname, sc, plyr)) = wof_labels.get(&pid) {
                        if *plyr == 3 || *plyr == 4 {
                            if !pname.eq_ignore_ascii_case(&name)
                                && !ctx_parts.iter().any(|p| p.eq_ignore_ascii_case(pname))
                            {
                                ctx_parts.push(pname.clone());
                            }
                        } else if *plyr == 1 {
                            let label = if !sc.is_empty() { sc } else { pname };
                            if !label.eq_ignore_ascii_case(&name)
                                && !ctx_parts.iter().any(|p| p.eq_ignore_ascii_case(label))
                            {
                                ctx_parts.push(label.clone());
                            }
                        }
                    }
                }
                let context = if ctx_parts.is_empty() {
                    default_context.to_string()
                } else {
                    ctx_parts.join(", ")
                };

                // Deduplicate street segments of the same normalized road within ~200m so address
                // pooling and autocomplete stay compact and clean.
                let cell_scale = if w_lyr == 1 { 500.0 } else { 200.0 };
                let key = (
                    w_lyr,
                    norm.clone(),
                    (lat * cell_scale).round() as i32,
                    (lon * cell_scale).round() as i32,
                );
                let new_idx = if let Some(&existing) = dedup_map.get(&key) {
                    existing
                } else {
                    let idx = out_entities.len() as u32;
                    dedup_map.insert(key, idx);
                    out_entities.push(WasmExportEntity {
                        layer: w_lyr,
                        lat: lat as f32,
                        lon: lon as f32,
                        pop_u8: (pop.clamp(0.0, 1.0) * 255.0).round() as u8,
                        name,
                        context,
                        norm,
                    });
                    idx
                };
                old_to_new.insert(old_id, new_idx);
                if w_lyr == 1 {
                    street_old_to_new.insert(old_id, new_idx);
                }
            }
        }

        if address_mode != MobileAddressMode::None && !street_old_to_new.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT street_entity_id, housenumber, lat, lon, postcode
                 FROM addresses
                 WHERE lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4",
            )?;
            let rows = stmt.query_map(params![min_lat, max_lat, min_lon, max_lon], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for row in rows {
                let (old_sid, hn, lat, lon, pc) = row?;
                if let Some(&new_sid) = street_old_to_new.get(&old_sid) {
                    addresses_input += 1;
                    addrs_by_street
                        .entry(new_sid)
                        .or_default()
                        .push((hn, lat, lon, pc));
                }
            }
        }
        let _ = old_to_new;
    }

    let mut street_keys: Vec<u32> = addrs_by_street.keys().copied().collect();
    street_keys.sort_unstable();
    let mut out_addresses: Vec<WasmExportAddress> = Vec::new();
    for sid in street_keys {
        let mut rows = addrs_by_street.remove(&sid).unwrap_or_default();
        rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        rows.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
        let kept = match address_mode {
            MobileAddressMode::Full => rows,
            MobileAddressMode::Compact => compact_street_addresses(&rows, 15.0, 4),
            MobileAddressMode::None => Vec::new(),
        };
        for (hn, lat, lon, postcode) in kept {
            out_addresses.push(WasmExportAddress {
                street_idx: sid,
                lat: lat as f32,
                lon: lon as f32,
                hn,
                postcode,
            });
        }
    }

    Ok((out_entities, out_addresses, addresses_input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_addresses_preserves_endpoints_alphanumeric_and_curves() {
        // Linear street: 100, 102, 104, ..., 140 (21 even addresses on a straight line) + 1 bent corner + 1 alphanumeric
        let mut rows = Vec::new();
        for i in 0..21 {
            let hn = (100 + i * 2).to_string();
            let lat = 37.7700 + (i as f64) * 0.0001;
            let lon = -122.4200;
            rows.push((hn, lat, lon, "94103".to_string()));
        }
        // Add a sharp bend (>40m off the straight line) at #106
        rows[3].2 = -122.4193; // ~60m east
        // Add alphanumeric house number
        rows.push(("102B".to_string(), 37.7701, -122.4200, "94103".to_string()));

        let thinned = compact_street_addresses(&rows, 15.0, 4);
        assert!(thinned.len() < rows.len(), "should thin redundant linear points");
        let hns: HashSet<&str> = thinned.iter().map(|r| r.0.as_str()).collect();
        assert!(hns.contains("100"), "keeps start endpoint");
        assert!(hns.contains("140"), "keeps end endpoint");
        assert!(hns.contains("106"), "keeps >15m bent corner");
        assert!(hns.contains("102B"), "keeps alphanumeric house number");
    }
}
