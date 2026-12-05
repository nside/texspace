use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Coord, Geometry, LineString};
use roaring::RoaringBitmap;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use s2rst::s2::{CellId, LatLng, Level};
use serde::{Deserialize, Serialize};
use texspace_ingest::{Layer, Source};
use texspace_spatial::wkb::decode_wkb;
use texspace_spatial::{cell_to_sqlite_i64, haversine_meters, Footprint, S2Footprint};
use texspace_text::decode_roaring;

use crate::builder::{decode_i64_vec, parse_leading_int};
use crate::schema::{apply_read_pragmas, apply_read_pragmas_with_budget};

#[derive(Clone, Debug)]
pub struct AttributeRow {
    pub attr_id: u32,
    pub norm: String,
    pub idf: f64,
    pub entity_count: u32,
    pub footprint: S2Footprint,
}

/// Lightweight local entity record returned by focus-scoped bounding-box queries
/// for generic Focus-Scoped Lazy AMR Expansion (Streets, Campuses, Landmarks, Venues).
#[derive(Clone, Debug)]
pub struct LocalEntityLite {
    pub entity_id: i64,
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub popularity: f64,
}

#[derive(Clone, Debug)]
pub struct EntityRecord {
    pub entity_id: i64,
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub popularity: f64,
    pub parents: Vec<i64>,
    pub geometry: Option<Geometry<f64>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HouseMatchKind {
    ParcelExact,
    AddressExact,
    StreetInterpolated,
}

impl HouseMatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HouseMatchKind::ParcelExact => "parcel",
            HouseMatchKind::AddressExact => "address",
            HouseMatchKind::StreetInterpolated => "interpolated",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParcelMatch {
    pub parcel_id: i64,
    pub apn_norm: String,
    pub apn_display: String,
    pub street_entity_id: Option<i64>,
    pub from_number: String,
    pub to_number: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub geometry: Option<Geometry<f64>>,
}

#[derive(Clone, Debug)]
pub struct HouseNumberResolution {
    pub kind: HouseMatchKind,
    pub street_entity_id: i64,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub parcel_id: Option<i64>,
    pub apn: Option<String>,
    pub parcel_geom: Option<Geometry<f64>>,
    pub building_snapped: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddressMatch {
    pub street_entity_id: i64,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub interpolated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WofLabel {
    pub wof_id: i64,
    pub name: String,
    pub shortcode: String,
    pub layer: Layer,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditReport {
    pub db_size_mb: f64,
    pub total_entities: i64,
    pub total_attributes: i64,
    pub total_trigrams: i64,
    pub total_attr_entity_cells: i64,
    pub total_addresses: i64,
    pub total_parcels: i64,
    pub linked_parcels: i64,
    pub by_source: Vec<(String, i64)>,
    pub by_layer: Vec<(String, i64)>,
    pub top_by_entity_count: Vec<(String, i64, i64)>,
    pub top_by_cell_count: Vec<(String, i64, i64)>,
}

const ATTR_CACHE_CAP: usize = 32_768;
const TRIGRAM_CACHE_CAP: usize = 8_192;
const WOF_LABEL_CACHE_CAP: usize = 8_192;

/// Read-only SQLite index reader configured with `query_only=ON` and `mmap_size=4GB`,
/// backed by bounded in-memory hot caches for exact attributes, trigram postings, and WOF labels.
/// Supports monolithic `.db` files and vertically partitioned `core.db` + `parcels.db` + `buildings.db`.
pub struct IndexReader {
    conn: Connection,
    parcels_conn: Option<Connection>,
    has_linked_parcels: bool,
    buildings_conn: Option<Connection>,
    attr_cache: RefCell<HashMap<String, Option<AttributeRow>>>,
    trigram_cache: RefCell<HashMap<u32, Option<RoaringBitmap>>>,
    wof_label_cache: RefCell<HashMap<i64, Option<WofLabel>>>,
}

impl IndexReader {
    /// Open a core SQLite index; automatically attaches sibling `parcels.db` and `buildings.db`
    /// sidecars when present in the same shard directory.
    pub fn open(path: &Path) -> Result<Self> {
        let sibling_parcels = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|&n| n == "core.db")
            .and_then(|_| path.parent().map(|d| d.join("parcels.db")))
            .filter(|p| p.exists());
        Self::open_with_parcels(path, sibling_parcels.as_deref())
    }

    pub fn open_with_parcels(core_path: &Path, parcels_path: Option<&Path>) -> Result<Self> {
        let sibling_buildings = core_path
            .parent()
            .map(|d| d.join("buildings.db"))
            .filter(|p| p.exists());
        Self::open_with_sidecars(core_path, parcels_path, sibling_buildings.as_deref())
    }

    /// Open a shard index with an explicit memory budget (`mmap_bytes`, `cache_kb`) for
    /// planet-scale multi-shard LRU pools (prevents 300+ shards from over-committing RAM).
    pub fn open_with_budget(
        core_path: &Path,
        parcels_path: Option<&Path>,
        mmap_bytes: i64,
        cache_kb: i64,
    ) -> Result<Self> {
        let sibling_buildings = core_path
            .parent()
            .map(|d| d.join("buildings.db"))
            .filter(|p| p.exists());
        Self::open_with_sidecars_budget(
            core_path,
            parcels_path,
            sibling_buildings.as_deref(),
            mmap_bytes,
            cache_kb,
        )
    }

    pub fn open_with_sidecars(
        core_path: &Path,
        parcels_path: Option<&Path>,
        buildings_path: Option<&Path>,
    ) -> Result<Self> {
        Self::open_with_sidecars_budget(
            core_path,
            parcels_path,
            buildings_path,
            4_294_967_296,
            131_072,
        )
    }

    fn open_with_sidecars_budget(
        core_path: &Path,
        parcels_path: Option<&Path>,
        buildings_path: Option<&Path>,
        mmap_bytes: i64,
        cache_kb: i64,
    ) -> Result<Self> {
        let conn = Connection::open_with_flags(
            core_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening TEXSPACE index {}", core_path.display()))?;
        if mmap_bytes == 4_294_967_296 && cache_kb == 131_072 {
            apply_read_pragmas(&conn)?;
        } else {
            apply_read_pragmas_with_budget(&conn, mmap_bytes, cache_kb)?;
        }

        let parcels_conn = match parcels_path {
            Some(pp) if pp.exists() => {
                let pc = Connection::open_with_flags(
                    pp,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .with_context(|| format!("opening parcels.db {}", pp.display()))?;
                // Respect caller's memory budget so multi-shard pools don't allocate 2 GB mmap + 32 MB cache
                // per shard per thread when `compact_budget` is enabled!
                let aux_mmap = (mmap_bytes / 2).clamp(67_108_864, 2_147_483_648);
                let aux_cache = (cache_kb / 4).clamp(2_048, 32_768);
                pc.execute_batch(&format!(
                    "PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = {aux_mmap}; PRAGMA cache_size = -{aux_cache};",
                ))?;
                Some(pc)
            }
            _ => None,
        };
        let parcels_db_ref = parcels_conn.as_ref().unwrap_or(&conn);
        let has_linked_parcels = parcels_db_ref
            .query_row(
                "SELECT 1 FROM parcels WHERE street_entity_id IS NOT NULL LIMIT 1",
                [],
                |_| Ok(()),
            )
            .is_ok();

        let buildings_conn = match buildings_path {
            Some(bp) if bp.exists() => {
                let bc = Connection::open_with_flags(
                    bp,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .with_context(|| format!("opening buildings.db {}", bp.display()))?;
                let aux_mmap = (mmap_bytes / 2).clamp(67_108_864, 2_147_483_648);
                let aux_cache = (cache_kb / 4).clamp(2_048, 32_768);
                bc.execute_batch(&format!(
                    "PRAGMA query_only = ON; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = {aux_mmap}; PRAGMA cache_size = -{aux_cache};",
                ))?;
                Some(bc)
            }
            _ => None,
        };

        Ok(Self {
            conn,
            parcels_conn,
            has_linked_parcels,
            buildings_conn,
            attr_cache: RefCell::new(HashMap::with_capacity(2048)),
            trigram_cache: RefCell::new(HashMap::with_capacity(1024)),
            wof_label_cache: RefCell::new(HashMap::with_capacity(512)),
        })
    }

    /// Read all key-value pairs from the `meta` table.
    pub fn read_meta(&self) -> Result<HashMap<String, String>> {
        let mut map = HashMap::new();
        let mut stmt = self.conn.prepare_cached("SELECT key, val FROM meta")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            let (k, v) = r?;
            map.insert(k, v);
        }
        Ok(map)
    }

    #[inline]
    fn parcels_db(&self) -> &Connection {
        self.parcels_conn.as_ref().unwrap_or(&self.conn)
    }

    #[inline]
    pub fn has_buildings(&self) -> bool {
        self.buildings_conn.is_some()
    }

    /// Snap a candidate coordinate `(lat, lon)` to the nearest building rooftop centroid in
    /// `buildings.db` within `max_snap_m` meters using an S2 Level-16 neighborhood seek (< 0.1 ms).
    /// Prefers full structures (`area_m2 >= 35`) over tiny sheds when both are nearby.
    pub fn snap_to_nearest_building(
        &self,
        lat: f64,
        lon: f64,
        max_snap_m: f64,
    ) -> Result<Option<(f64, f64, f64)>> {
        let Some(bconn) = self.buildings_conn.as_ref() else {
            return Ok(None);
        };
        if max_snap_m <= 0.0 {
            return Ok(None);
        }
        let step_lat = max_snap_m.min(65.0) / 111_132.0;
        let step_lon = max_snap_m.min(65.0) / (111_319.0 * lat.to_radians().cos().abs().max(0.2));
        let mut cells = Vec::with_capacity(9);
        for &dy in &[-step_lat, 0.0, step_lat] {
            for &dx in &[-step_lon, 0.0, step_lon] {
                let cid = CellId::from_lat_lng(&LatLng::from_degrees(lat + dy, lon + dx))
                    .parent_at_level(Level::new(16))
                    .0;
                cells.push(cell_to_sqlite_i64(cid));
            }
        }
        cells.sort_unstable();
        cells.dedup();

        let ph = vec!["?"; cells.len()].join(",");
        let sql = format!(
            "SELECT lat, lon, area_m2 FROM buildings WHERE s2_cell_16 IN ({ph})"
        );
        let mut stmt = bconn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(cells.iter()), |r| {
            Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?))
        })?;

        let mut best: Option<(f64, f64, f64, f64)> = None; // (score, lat, lon, dist_m)
        for r in rows {
            let (bla, blo, area) = r?;
            let d = haversine_meters(lat, lon, bla, blo);
            if d > max_snap_m {
                continue;
            }
            // Gently prefer full building footprints (>= 35 m²) over small backyard sheds.
            let penalty = if area < 35.0 { 12.0 } else { 0.0 };
            let cost = d + penalty;
            if best.is_none_or(|(bc, _, _, _)| cost < bc) {
                best = Some((cost, bla, blo, d));
            }
        }
        Ok(best.map(|(_, bla, blo, d)| (bla, blo, d)))
    }

    /// Fast B-tree prefix range scan on `attributes(norm)` for sub-3ms autocomplete.
    /// Returns `(attr_id, norm, entity_count)` ordered by `entity_count DESC`.
    pub fn lookup_attributes_by_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<(u32, String, u32)>> {
        if prefix.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let Some(upper) = prefix_upper_bound(prefix) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT attr_id, norm, entity_count
             FROM attributes
             WHERE norm >= ?1 AND norm < ?2
             LIMIT ?3",
        )?;
        let scan_cap = (limit * 12).clamp(60, 400) as i64;
        let rows = stmt.query_map(rusqlite::params![prefix, upper, scan_cap], |r| {
            Ok((
                r.get::<_, i64>(0)? as u32,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u32,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out.sort_unstable_by(|a, b| {
            // Exact prefix equality first, then higher entity count / shorter cleaner names.
            (b.1 == prefix)
                .cmp(&(a.1 == prefix))
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| b.2.cmp(&a.2))
        });
        out.truncate(limit);
        Ok(out)
    }

    /// Lookup up to `limit` entity IDs attached to `attr_id` (used for autocomplete).
    pub fn lookup_entities_for_attr(&self, attr_id: u32, limit: usize) -> Result<Vec<i64>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT entity_id FROM attr_entity_cells WHERE attr_id = ?1 LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![attr_id as i64, limit as i64], |r| {
            r.get::<_, i64>(0)
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Fetch full entity records (including WKB geometry & parents) by layer within a bounding box
    /// (used for reverse geocoding PIP hierarchy, street polyline distance, and nearby POIs).
    pub fn fetch_entities_by_layers_in_bbox(
        &self,
        layers: &[Layer],
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        per_layer_limit: usize,
    ) -> Result<Vec<EntityRecord>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb
             FROM entities
             WHERE layer = ?1
               AND lat BETWEEN ?2 AND ?3
               AND lon BETWEEN ?4 AND ?5
             LIMIT ?6",
        )?;
        let mut out = Vec::new();
        for &layer in layers {
            let rows = stmt.query_map(
                rusqlite::params![
                    layer as i64,
                    min_lat,
                    max_lat,
                    min_lon,
                    max_lon,
                    per_layer_limit as i64
                ],
                |r| {
                    let parents_blob: Vec<u8> = r.get(8)?;
                    let wkb_blob: Vec<u8> = r.get(9)?;
                    Ok(EntityRecord {
                        entity_id: r.get(0)?,
                        source: Source::from_u8(r.get::<_, i64>(1)? as u8),
                        layer: Layer::from_u8(r.get::<_, i64>(2)? as u8),
                        source_id: r.get(3)?,
                        name: r.get(4)?,
                        lat: r.get(5)?,
                        lon: r.get(6)?,
                        popularity: r.get(7)?,
                        parents: decode_i64_vec(&parents_blob),
                        geometry: decode_wkb(&wkb_blob).ok(),
                    })
                },
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Lookup candidate parcels near `(lat, lon)` for Tier-1 point-in-polygon reverse geocoding.
    pub fn lookup_parcels_near(
        &self,
        lat: f64,
        lon: f64,
        dlat: f64,
        dlon: f64,
        limit: usize,
    ) -> Result<Vec<ParcelMatch>> {
        let mut stmt = self.parcels_db().prepare_cached(
            "SELECT parcel_id, apn_norm, apn_display, street_entity_id, from_number, to_number, lat, lon, postcode, geom_wkb
             FROM parcels
             WHERE lat BETWEEN ?1 AND ?2 AND lon BETWEEN ?3 AND ?4
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![lat - dlat, lat + dlat, lon - dlon, lon + dlon, limit as i64],
            |r| {
                let wkb: Vec<u8> = r.get(9)?;
                Ok(ParcelMatch {
                    parcel_id: r.get(0)?,
                    apn_norm: r.get(1)?,
                    apn_display: r.get(2)?,
                    street_entity_id: r.get(3)?,
                    from_number: r.get(4)?,
                    to_number: r.get(5)?,
                    lat: r.get(6)?,
                    lon: r.get(7)?,
                    postcode: r.get(8)?,
                    geometry: decode_wkb(&wkb).ok(),
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Fetch address points attached to a set of nearby street entity IDs (zero-index-overhead
    /// Tier-2 reverse geocoding via `addresses` PRIMARY KEY `(street_entity_id, housenumber)`).
    #[allow(clippy::type_complexity)]
    pub fn fetch_addresses_for_streets(
        &self,
        street_ids: &[i64],
        per_street_limit: usize,
    ) -> Result<Vec<(i64, String, f64, f64, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT housenumber, lat, lon, postcode FROM addresses
             WHERE street_entity_id = ?1 LIMIT ?2",
        )?;
        let mut out = Vec::new();
        for &sid in street_ids {
            let rows = stmt.query_map(rusqlite::params![sid, per_street_limit as i64], |r| {
                Ok((
                    sid,
                    r.get::<_, String>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Fetch address points on `street_ids` filtered to a geographic bounding box so long streets
    /// with hundreds or thousands of house numbers never truncate nearby addresses alphabetically.
    #[allow(clippy::type_complexity)]
    pub fn fetch_addresses_for_streets_in_bbox(
        &self,
        street_ids: &[i64],
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        per_street_limit: usize,
    ) -> Result<Vec<(i64, String, f64, f64, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT housenumber, lat, lon, postcode FROM addresses
             WHERE street_entity_id = ?1
               AND lat BETWEEN ?2 AND ?3
               AND lon BETWEEN ?4 AND ?5
             LIMIT ?6",
        )?;
        let mut out = Vec::new();
        for &sid in street_ids {
            let rows = stmt.query_map(
                rusqlite::params![sid, min_lat, max_lat, min_lon, max_lon, per_street_limit as i64],
                |r| {
                    Ok((
                        sid,
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Batched exact lookup for normalized subsequence strings with per-reader hot caching.
    pub fn lookup_exact_attributes(&self, norms: &[String]) -> Result<Vec<AttributeRow>> {
        if norms.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(norms.len());
        let mut misses: Vec<&String> = Vec::new();
        {
            let cache = self.attr_cache.borrow();
            for n in norms {
                if let Some(entry) = cache.get(n) {
                    if let Some(row) = entry {
                        out.push(row.clone());
                    }
                } else {
                    misses.push(n);
                }
            }
        }
        if misses.is_empty() {
            return Ok(out);
        }

        let mut fetched: HashMap<String, AttributeRow> = HashMap::new();
        for chunk in misses.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT attr_id, norm, idf, entity_count, footprint
                 FROM attributes WHERE norm IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), map_attr_row)?;
            for r in rows {
                let row = r?;
                fetched.insert(row.norm.clone(), row);
            }
        }

        let mut cache = self.attr_cache.borrow_mut();
        if cache.len() + misses.len() > ATTR_CACHE_CAP {
            cache.clear();
        }
        for n in misses {
            if let Some(row) = fetched.remove(n) {
                cache.insert(n.clone(), Some(row.clone()));
                out.push(row);
            } else {
                cache.insert(n.clone(), None);
            }
        }
        Ok(out)
    }

    /// Batched trigram posting lookup returning `gram -> RoaringBitmap` with per-reader hot caching.
    pub fn lookup_trigram_postings(&self, grams: &[u32]) -> Result<HashMap<u32, RoaringBitmap>> {
        let mut out = HashMap::new();
        if grams.is_empty() {
            return Ok(out);
        }
        let mut misses: Vec<u32> = Vec::new();
        {
            let cache = self.trigram_cache.borrow();
            for &g in grams {
                if let Some(entry) = cache.get(&g) {
                    if let Some(bm) = entry {
                        out.insert(g, bm.clone());
                    }
                } else {
                    misses.push(g);
                }
            }
        }
        if misses.is_empty() {
            return Ok(out);
        }

        let mut fetched: HashMap<u32, RoaringBitmap> = HashMap::new();
        for chunk in misses.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT gram, postings FROM trigram_postings WHERE gram IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|&g| g as i64)),
                |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, Vec<u8>>(1)?)),
            )?;
            for r in rows {
                let (gram, bytes) = r?;
                if let Ok(bm) = decode_roaring(&bytes) {
                    fetched.insert(gram, bm);
                }
            }
        }

        let mut cache = self.trigram_cache.borrow_mut();
        if cache.len() + misses.len() > TRIGRAM_CACHE_CAP {
            cache.clear();
        }
        for g in misses {
            if let Some(bm) = fetched.remove(&g) {
                cache.insert(g, Some(bm.clone()));
                out.insert(g, bm);
            } else {
                cache.insert(g, None);
            }
        }
        Ok(out)
    }

    /// Batched attribute fetch by `attr_id` (used for fuzzy candidate re-scoring & footprints).
    pub fn fetch_attributes_by_ids(&self, ids: &[u32]) -> Result<Vec<AttributeRow>> {
        let mut out = Vec::new();
        if ids.is_empty() {
            return Ok(out);
        }
        for chunk in ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT attr_id, norm, idf, entity_count, footprint
                 FROM attributes WHERE attr_id IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|&id| id as i64)),
                map_attr_row,
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Lightweight fetch of `(attr_id, norm)` without reading footprint blobs (for fast fuzzy verification).
    pub fn fetch_attribute_norms(&self, ids: &[u32]) -> Result<Vec<(u32, String)>> {
        let mut out = Vec::new();
        if ids.is_empty() {
            return Ok(out);
        }
        for chunk in ids.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT attr_id, norm FROM attributes WHERE attr_id IN ({placeholders})");
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(chunk.iter().map(|&id| id as i64)),
                |r| Ok((r.get::<_, i64>(0)? as u32, r.get::<_, String>(1)?)),
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Resolve entity IDs matching `attr_id` whose S2 covering overlaps `focus`.
    /// Queries BOTH:
    ///   1. Descendant/fine cells inside `focus` (`cell_id BETWEEN range_min AND range_max`)
    ///   2. Coarser enclosing ancestor polygons (`cell_id IN (ancestors)`)
    pub fn lookup_entities_for_attr_focus(
        &self,
        attr_id: u32,
        focus: &S2Footprint,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let (ranges, ancestors) = focus.sqlite_query_terms();
        let mut seen: HashSet<i64> = HashSet::new();
        let mut result = Vec::new();

        // 1. Descendant range scans
        let mut range_stmt = self.conn.prepare_cached(
            "SELECT DISTINCT entity_id FROM attr_entity_cells
             WHERE attr_id = ?1 AND cell_id BETWEEN ?2 AND ?3
             LIMIT ?4",
        )?;
        for (lo, hi) in ranges {
            let remaining = limit.saturating_sub(result.len());
            if remaining == 0 {
                break;
            }
            let rows = range_stmt.query_map(
                rusqlite::params![attr_id as i64, lo, hi, remaining as i64],
                |r| r.get::<_, i64>(0),
            )?;
            for r in rows {
                let eid = r?;
                if seen.insert(eid) {
                    result.push(eid);
                    if result.len() >= limit {
                        break;
                    }
                }
            }
        }

        // 2. Coarser enclosing ancestor lookups
        if result.len() < limit && !ancestors.is_empty() {
            for chunk in ancestors.chunks(400) {
                let remaining = limit.saturating_sub(result.len());
                if remaining == 0 {
                    break;
                }
                let ph = vec!["?"; chunk.len()].join(",");
                let sql = format!(
                    "SELECT DISTINCT entity_id FROM attr_entity_cells
                     WHERE attr_id = ?1 AND cell_id IN ({ph})
                     LIMIT {remaining}"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut pvec: Vec<i64> = Vec::with_capacity(chunk.len() + 1);
                pvec.push(attr_id as i64);
                pvec.extend_from_slice(chunk);
                let rows = stmt.query_map(params_from_iter(pvec.iter()), |r| r.get::<_, i64>(0))?;
                for r in rows {
                    let eid = r?;
                    if seen.insert(eid) {
                        result.push(eid);
                    }
                }
            }
        }

        Ok(result)
    }

    /// Fetch lightweight entity records across one or more layers within a compact bounding box
    /// (uses `idx_entities_layer_lat_lon` for sub-millisecond focus-scoped lazy AMR expansion).
    pub fn fetch_local_entities_in_bbox(
        &self,
        layers: &[Layer],
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        per_layer_limit: usize,
    ) -> Result<Vec<LocalEntityLite>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity
             FROM entities
             WHERE layer = ?1
               AND lat BETWEEN ?2 AND ?3
               AND lon BETWEEN ?4 AND ?5
             LIMIT ?6",
        )?;
        let mut out = Vec::new();
        for &layer in layers {
            let rows = stmt.query_map(
                rusqlite::params![
                    layer as i64,
                    min_lat,
                    max_lat,
                    min_lon,
                    max_lon,
                    per_layer_limit as i64
                ],
                |r| {
                    Ok(LocalEntityLite {
                        entity_id: r.get(0)?,
                        source: Source::from_u8(r.get::<_, i64>(1)? as u8),
                        layer: Layer::from_u8(r.get::<_, i64>(2)? as u8),
                        source_id: r.get(3)?,
                        name: r.get(4)?,
                        lat: r.get(5)?,
                        lon: r.get(6)?,
                        popularity: r.get(7)?,
                    })
                },
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Fetch lightweight local entities inside a city/focus bounding box whose lowercase name
    /// contains at least one of up to 3 distinctive ASCII/Unicode stem substrings.
    /// Avoids `LIMIT` truncation in megacities (São Paulo, Paris, NYC, Madrid, Chicago) during
    /// unordered token-bag POI rescue (`"EMEF Ileusa Caetano Da Silva, Profa."` -> `"EMEF Profa Ileusa..."`).
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_local_entities_matching_tokens(
        &self,
        layers: &[Layer],
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        stems: &[&str],
        per_layer_limit: usize,
    ) -> Result<Vec<LocalEntityLite>> {
        if stems.is_empty() {
            return self.fetch_local_entities_in_bbox(
                layers,
                min_lat,
                min_lon,
                max_lat,
                max_lon,
                per_layer_limit,
            );
        }
        let s0 = stems[0];
        let s1 = stems.get(1).copied().unwrap_or(s0);
        let s2 = stems.get(2).copied().unwrap_or(s0);
        let mut stmt = self.conn.prepare_cached(
            "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity
             FROM entities
             WHERE layer = ?1
               AND lat BETWEEN ?2 AND ?3
               AND lon BETWEEN ?4 AND ?5
               AND (instr(lower(name), ?6) > 0 OR instr(lower(name), ?7) > 0 OR instr(lower(name), ?8) > 0)
             LIMIT ?9",
        )?;
        let mut out = Vec::new();
        for &layer in layers {
            let rows = stmt.query_map(
                rusqlite::params![
                    layer as i64,
                    min_lat,
                    max_lat,
                    min_lon,
                    max_lon,
                    s0,
                    s1,
                    s2,
                    per_layer_limit as i64
                ],
                |r| {
                    Ok(LocalEntityLite {
                        entity_id: r.get(0)?,
                        source: Source::from_u8(r.get::<_, i64>(1)? as u8),
                        layer: Layer::from_u8(r.get::<_, i64>(2)? as u8),
                        source_id: r.get(3)?,
                        name: r.get(4)?,
                        lat: r.get(5)?,
                        lon: r.get(6)?,
                        popularity: r.get(7)?,
                    })
                },
            )?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Fetch Street entities within a compact lat/lon bounding box for spatial-constrained
    /// local fuzzy rescue (uses `idx_entities_layer_lat_lon` when present).
    #[allow(clippy::type_complexity)]
    pub fn fetch_streets_in_bbox(
        &self,
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        limit: usize,
    ) -> Result<Vec<(i64, String, f64, f64, f32)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT entity_id, name, lat, lon, popularity
             FROM entities
             WHERE layer = ?1
               AND lat BETWEEN ?2 AND ?3
               AND lon BETWEEN ?4 AND ?5
             LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![
                Layer::Street as i64,
                min_lat,
                max_lat,
                min_lon,
                max_lon,
                limit as i64
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)? as f32,
                ))
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Check whether an exact `attr_id` maps to at least one `Layer::PostalCode` (layer = 7) entity.
    /// Used to safely admit 4-digit global postal codes (CH/AT/AU/BE/DK/NO/ZA/NZ) without letting
    /// random 4-digit numbered US forest roads hijack house-number parsing.
    pub fn attr_has_postalcode(&self, attr_id: u32) -> Result<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM attr_entity_cells x
             JOIN entities e ON x.entity_id = e.entity_id
             WHERE x.attr_id = ?1 AND e.layer = 7
             LIMIT 1",
        )?;
        Ok(stmt.exists(rusqlite::params![attr_id as i64])?)
    }

    /// Expand a matched street `attr_id` to sibling `Layer::Street` entities within `±radius_deg`
    /// of `(center_lat, center_lon)` — rescues rural/suburban addresses whose postal code is a
    /// single GeoNames point centroid several km away from the actual house number on a long road.
    pub fn lookup_street_entities_for_attr_near(
        &self,
        attr_id: u32,
        center_lat: f64,
        center_lon: f64,
        radius_deg: f64,
        limit: usize,
    ) -> Result<Vec<EntityRecord>> {
        let min_lat = center_lat - radius_deg;
        let max_lat = center_lat + radius_deg;
        let cos_lat = center_lat.to_radians().cos().abs().max(0.2);
        let dlon = radius_deg / cos_lat;
        let min_lon = center_lon - dlon;
        let max_lon = center_lon + dlon;

        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT e.entity_id, e.source, e.layer, e.source_id, e.name, e.lat, e.lon,
                    e.popularity, e.parents, e.geom_wkb
             FROM attr_entity_cells x
             JOIN entities e ON x.entity_id = e.entity_id
             WHERE x.attr_id = ?1
               AND e.layer = 9
               AND e.lat BETWEEN ?2 AND ?3
               AND e.lon BETWEEN ?4 AND ?5
             LIMIT ?6",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![
                attr_id as i64,
                min_lat,
                max_lat,
                min_lon,
                max_lon,
                limit as i64
            ],
            |r| {
                let parents_blob: Vec<u8> = r.get(8)?;
                let wkb_blob: Vec<u8> = r.get(9)?;
                Ok(EntityRecord {
                    entity_id: r.get(0)?,
                    source: Source::from_u8(r.get::<_, i64>(1)? as u8),
                    layer: Layer::from_u8(r.get::<_, i64>(2)? as u8),
                    source_id: r.get(3)?,
                    name: r.get(4)?,
                    lat: r.get(5)?,
                    lon: r.get(6)?,
                    popularity: r.get(7)?,
                    parents: decode_i64_vec(&parents_blob),
                    geometry: decode_wkb(&wkb_blob).ok(),
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Fetch full entity records (including WKB geometry & WOF parents) for final resolved IDs.
    pub fn fetch_entities_by_ids(&self, ids: &[i64]) -> Result<Vec<EntityRecord>> {
        let mut out = Vec::new();
        if ids.is_empty() {
            return Ok(out);
        }
        for chunk in ids.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb
                 FROM entities WHERE entity_id IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                let parents_blob: Vec<u8> = r.get(8)?;
                let wkb_blob: Vec<u8> = r.get(9)?;
                Ok(EntityRecord {
                    entity_id: r.get(0)?,
                    source: Source::from_u8(r.get::<_, i64>(1)? as u8),
                    layer: Layer::from_u8(r.get::<_, i64>(2)? as u8),
                    source_id: r.get(3)?,
                    name: r.get(4)?,
                    lat: r.get(5)?,
                    lon: r.get(6)?,
                    popularity: r.get(7)?,
                    parents: decode_i64_vec(&parents_blob),
                    geometry: decode_wkb(&wkb_blob).ok(),
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Direct exact parcel lookup by normalized APN or Hawaii TMK (`"7261001"`, `"121010042"`).
    pub fn lookup_parcels_by_apn(&self, apn_norm: &str) -> Result<Vec<ParcelMatch>> {
        let mut stmt = self.parcels_db().prepare_cached(
            "SELECT parcel_id, apn_norm, apn_display, street_entity_id, from_number, to_number, lat, lon, postcode, geom_wkb
             FROM parcels WHERE apn_norm = ?1 LIMIT 20",
        )?;
        let rows = stmt.query_map(rusqlite::params![apn_norm], |r| {
            let wkb: Vec<u8> = r.get(9)?;
            Ok(ParcelMatch {
                parcel_id: r.get(0)?,
                apn_norm: r.get(1)?,
                apn_display: r.get(2)?,
                street_entity_id: r.get(3)?,
                from_number: r.get(4)?,
                to_number: r.get(5)?,
                lat: r.get(6)?,
                lon: r.get(7)?,
                postcode: r.get(8)?,
                geometry: decode_wkb(&wkb).ok(),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Three-tier house-number resolution on a single street entity.
    pub fn resolve_house_number(
        &self,
        street_entity_id: i64,
        housenumber: &str,
    ) -> Result<Option<HouseNumberResolution>> {
        self.resolve_house_number_pooled(&[street_entity_id], housenumber, &[], None)
    }

    /// Three-tier house-number resolution across one or more sibling segments of the same street
    /// (pooling anchors across Level-10 S2 cell borders):
    ///   1. **Exact Parcel Match** (`parcels` table): exact string or numeric base fallback (`1037c` -> `1037`)
    ///      or tight parcel range (`from_num_int <= n <= to_num_int`, span <= 20) -> parcel polygon + APN.
    ///   2. **Exact Address Point Match** (`addresses` table: exact string or numeric base fallback).
    ///   3. **Outlier-Filtered Along-Polyline Interpolation Fallback** (with capped short-range extrapolation).
    pub fn resolve_house_number_pooled(
        &self,
        street_entity_ids: &[i64],
        housenumber: &str,
        street_geoms: &[&Geometry<f64>],
        focus_center: Option<(f64, f64)>,
    ) -> Result<Option<HouseNumberResolution>> {
        self.resolve_house_number_pooled_with_postcodes(
            street_entity_ids,
            housenumber,
            street_geoms,
            focus_center,
            &[],
        )
    }

    pub fn resolve_house_number_pooled_with_postcodes(
        &self,
        street_entity_ids: &[i64],
        housenumber: &str,
        street_geoms: &[&Geometry<f64>],
        focus_center: Option<(f64, f64)>,
        preferred_postcodes: &[String],
    ) -> Result<Option<HouseNumberResolution>> {
        if street_entity_ids.is_empty() {
            return Ok(None);
        }
        let target_num = parse_leading_int(housenumber);
        let base_num_str = target_num.map(|n| n.to_string());
        let try_base = base_num_str
            .as_deref()
            .is_some_and(|b| b != housenumber);

        // Tier 1a: Exact parcel string match on `from_number` (exact, then alphanumeric base fallback).
        // Skip entirely when this shard's `parcels.db` carries polygon-only/APN-only records with no
        // `street_entity_id` links (avoids hundreds of futile cold B-tree probes on multi-million-parcel shards).
        if self.has_linked_parcels {
            let mut stmt = self.parcels_db().prepare_cached(
                "SELECT parcel_id, apn_display, lat, lon, postcode, geom_wkb
                 FROM parcels
                 WHERE street_entity_id = ?1 AND from_number = ?2
                 ORDER BY parcel_id ASC
                 LIMIT 64",
            )?;
            let pick_parcel_stack = |rows: Vec<HouseNumberResolution>| -> Option<HouseNumberResolution> {
                if rows.is_empty() {
                    return None;
                }
                if rows.len() == 1 {
                    return rows.into_iter().next();
                }
                let pool: Vec<HouseNumberResolution> = if !preferred_postcodes.is_empty() {
                    let matched: Vec<_> = rows
                        .iter()
                        .filter(|r| postcode_matches_any(&r.postcode, preferred_postcodes))
                        .cloned()
                        .collect();
                    if matched.is_empty() {
                        rows
                    } else {
                        matched
                    }
                } else {
                    rows
                };
                let n = pool.len() as f64;
                let avg_lat = pool.iter().map(|r| r.lat).sum::<f64>() / n;
                let avg_lon = pool.iter().map(|r| r.lon).sum::<f64>() / n;
                pool.into_iter().min_by(|a, b| {
                    let da = haversine_meters(a.lat, a.lon, avg_lat, avg_lon);
                    let db = haversine_meters(b.lat, b.lon, avg_lat, avg_lon);
                    da.total_cmp(&db)
                        .then_with(|| a.parcel_id.cmp(&b.parcel_id))
                })
            };
            let mut collect_exact = |hn_lookup: &str| -> Result<Option<HouseNumberResolution>> {
                let mut wrong_pc_stack: Vec<HouseNumberResolution> = Vec::new();
                for &sid in street_entity_ids {
                    let mapped = stmt.query_map(rusqlite::params![sid, hn_lookup], |r| {
                        let wkb: Vec<u8> = r.get(5)?;
                        Ok(HouseNumberResolution {
                            kind: HouseMatchKind::ParcelExact,
                            street_entity_id: sid,
                            housenumber: housenumber.to_string(),
                            lat: r.get(2)?,
                            lon: r.get(3)?,
                            postcode: r.get(4)?,
                            parcel_id: Some(r.get(0)?),
                            apn: Some(r.get(1)?),
                            parcel_geom: decode_wkb(&wkb).ok(),
                            building_snapped: false,
                        })
                    })?;
                    let mut stack = Vec::new();
                    for r in mapped {
                        stack.push(r?);
                    }
                    if stack.is_empty() {
                        continue;
                    }
                    if preferred_postcodes.is_empty()
                        || stack
                            .iter()
                            .any(|p| postcode_matches_any(&p.postcode, preferred_postcodes))
                    {
                        return Ok(pick_parcel_stack(stack));
                    }
                    if wrong_pc_stack.is_empty() {
                        wrong_pc_stack = stack;
                    }
                }
                Ok(pick_parcel_stack(wrong_pc_stack))
            };

            if let Some(res) = collect_exact(housenumber)? {
                return Ok(Some(res));
            }
            if try_base {
                let bstr = base_num_str.as_deref().unwrap();
                if let Some(res) = collect_exact(bstr)? {
                    return Ok(Some(res));
                }
            }
        }

        // Tier 1b: Exact parcel range match (e.g. multi-door building parcel spanning 100-104)
        if let Some(tnum) = target_num.filter(|_| self.has_linked_parcels) {
            let mut stmt = self.parcels_db().prepare_cached(
                "SELECT parcel_id, apn_display, from_num_int, to_num_int, lat, lon, postcode, geom_wkb
                 FROM parcels
                 WHERE street_entity_id = ?1
                   AND from_num_int <= ?2 AND to_num_int >= ?2
                   AND (to_num_int - from_num_int) <= 20
                 ORDER BY (to_num_int - from_num_int) ASC
                 LIMIT 5",
            )?;
            let mut fallback_range = None;
            for &sid in street_entity_ids {
                let rows = stmt.query_map(rusqlite::params![sid, tnum], |r| {
                    let wkb: Vec<u8> = r.get(7)?;
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, f64>(4)?,
                        r.get::<_, f64>(5)?,
                        r.get::<_, String>(6)?,
                        decode_wkb(&wkb).ok(),
                    ))
                })?;
                for r in rows {
                    let (pid, apn, lo, _hi, la, lo_coord, pc, geom) = r?;
                    let cand = HouseNumberResolution {
                        kind: HouseMatchKind::ParcelExact,
                        street_entity_id: sid,
                        housenumber: housenumber.to_string(),
                        lat: la,
                        lon: lo_coord,
                        postcode: pc,
                        parcel_id: Some(pid),
                        apn: Some(apn),
                        parcel_geom: geom,
                        building_snapped: false,
                    };
                    if (lo & 1) == (tnum & 1) {
                        return Ok(Some(cand));
                    }
                    if fallback_range.is_none() {
                        fallback_range = Some(cand);
                    }
                }
            }
            if let Some(cand) = fallback_range {
                return Ok(Some(cand));
            }
        }

        // Tier 2: Exact address-point match (`addresses` table: exact, then alphanumeric base fallback).
        // When `preferred_postcodes` is non-empty, strictly prefer the exact rooftop whose stored
        // postcode matches the query postcode; if ONLY a conflicting-postcode exact address exists,
        // hold it as a fallback and let Tier 3 attempt postcode-concordant interpolation first!
        let mut wrong_pc_exact_fallback: Option<HouseNumberResolution> = None;
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT lat, lon, postcode FROM addresses
                 WHERE street_entity_id = ?1 AND housenumber = ?2",
            )?;
            for &sid in street_entity_ids {
                if let Ok(res) = stmt.query_row(rusqlite::params![sid, housenumber], |r| {
                    Ok(HouseNumberResolution {
                        kind: HouseMatchKind::AddressExact,
                        street_entity_id: sid,
                        housenumber: housenumber.to_string(),
                        lat: r.get(0)?,
                        lon: r.get(1)?,
                        postcode: r.get(2)?,
                        parcel_id: None,
                        apn: None,
                        parcel_geom: None,
                        building_snapped: false,
                    })
                }) {
                    if preferred_postcodes.is_empty()
                        || postcode_matches_any(&res.postcode, preferred_postcodes)
                    {
                        return Ok(Some(res));
                    }
                    if wrong_pc_exact_fallback.is_none() {
                        wrong_pc_exact_fallback = Some(res);
                    }
                }
            }
            if try_base {
                let bstr = base_num_str.as_deref().unwrap();
                for &sid in street_entity_ids {
                    if let Ok(res) = stmt.query_row(rusqlite::params![sid, bstr], |r| {
                        Ok(HouseNumberResolution {
                            kind: HouseMatchKind::AddressExact,
                            street_entity_id: sid,
                            housenumber: housenumber.to_string(),
                            lat: r.get(0)?,
                            lon: r.get(1)?,
                            postcode: r.get(2)?,
                            parcel_id: None,
                            apn: None,
                            parcel_geom: None,
                            building_snapped: false,
                        })
                    }) {
                        if preferred_postcodes.is_empty()
                            || postcode_matches_any(&res.postcode, preferred_postcodes)
                        {
                            return Ok(Some(res));
                        }
                        if wrong_pc_exact_fallback.is_none() {
                            wrong_pc_exact_fallback = Some(res);
                        }
                    }
                }
            }
        }

        // Tier 3: Outlier-filtered along-polyline interpolation across pooled sibling street anchors
        let Some(tnum) = target_num.filter(|&n| n > 0 && n <= 99_999) else {
            return Ok(wrong_pc_exact_fallback);
        };

        let mut anchors: Vec<(i64, f64, f64, String)> = Vec::new();
        if self.has_linked_parcels {
            let mut stmt = self.parcels_db().prepare_cached(
                "SELECT from_num_int, lat, lon, postcode FROM parcels
                 WHERE street_entity_id = ?1 AND from_num_int IS NOT NULL
                 LIMIT 2000",
            )?;
            for &sid in street_entity_ids {
                let rows = stmt.query_map(rusqlite::params![sid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for r in rows {
                    anchors.push(r?);
                }
            }
        }
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT housenumber, lat, lon, postcode FROM addresses
                 WHERE street_entity_id = ?1 LIMIT 2000",
            )?;
            for &sid in street_entity_ids {
                let rows = stmt.query_map(rusqlite::params![sid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for r in rows {
                    let (hn, la, lo, pc) = r?;
                    if let Some(n) = parse_leading_int(&hn) {
                        anchors.push((n, la, lo, pc));
                    }
                }
            }
        }

        // If the query included explicit postcodes and >= 2 anchors share one, interpolate strictly
        // on the postcode-concordant anchors so distant sibling streets never skew interpolation.
        let pc_anchors: Vec<(i64, f64, f64, String)> = if !preferred_postcodes.is_empty() {
            anchors
                .iter()
                .filter(|(_, _, _, pc)| postcode_matches_any(pc, preferred_postcodes))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        // When a single rooftop on this street matches the exact query postcode (e.g. a 6-character
        // block postcode like Dutch `2012ST` on a merged multi-municipality street) and sits within
        // 40 house numbers of the requested number, snap to it rather than jumping kilometers away
        // to a conflicting-postcode exact match or street centroid.
        if pc_anchors.len() == 1 {
            let (n, mut lat, mut lon, ref pc) = pc_anchors[0];
            if (n - tnum).abs() <= 40 {
                let mut building_snapped = false;
                if let Ok(Some((bla, blo, _d))) = self.snap_to_nearest_building(lat, lon, 45.0) {
                    lat = bla;
                    lon = blo;
                    building_snapped = true;
                }
                return Ok(Some(HouseNumberResolution {
                    kind: HouseMatchKind::StreetInterpolated,
                    street_entity_id: street_entity_ids[0],
                    housenumber: housenumber.to_string(),
                    lat,
                    lon,
                    postcode: pc.clone(),
                    parcel_id: None,
                    apn: None,
                    parcel_geom: None,
                    building_snapped,
                }));
            }
        }
        if anchors.len() < 2 {
            return Ok(wrong_pc_exact_fallback);
        }
        if pc_anchors.len() < 2 && wrong_pc_exact_fallback.is_some() {
            return Ok(wrong_pc_exact_fallback);
        }
        // Bracketing interpolation always beats endpoint extrapolation; prefer same-parity
        // bracketing unless mixed-parity offers a much tighter bracket across the street.
        // If postcode-filtered anchors alone cannot bracket/extrapolate (e.g. house #5672 sits
        // right on a ZIP border between #5317 in 33021 and #5900 in 33023), fall back to all
        // anchors on this street!
        let interp = if pc_anchors.len() >= 2 {
            resolve_interpolated_from_anchors(&pc_anchors, tnum, street_geoms, focus_center)
                .or_else(|| {
                    resolve_interpolated_from_anchors(&anchors, tnum, street_geoms, focus_center)
                })
        } else {
            resolve_interpolated_from_anchors(&anchors, tnum, street_geoms, focus_center)
        };

        if let Some((mut lat, mut lon, postcode)) = interp {
            // Tier 2.5: Building-Snapped Rooftop Precision — if `buildings.db` is attached, snap
            // the interpolated street-side coordinate onto the nearest building footprint within 45m.
            let mut building_snapped = false;
            if let Ok(Some((bla, blo, _d))) = self.snap_to_nearest_building(lat, lon, 45.0) {
                lat = bla;
                lon = blo;
                building_snapped = true;
            }
            return Ok(Some(HouseNumberResolution {
                kind: HouseMatchKind::StreetInterpolated,
                street_entity_id: street_entity_ids[0],
                housenumber: housenumber.to_string(),
                lat,
                lon,
                postcode,
                parcel_id: None,
                apn: None,
                parcel_geom: None,
                building_snapped,
            }));
        }
        Ok(wrong_pc_exact_fallback)
    }

    /// Re-interpolate a house number strictly from anchors on `street_entity_ids` that satisfy
    /// `keep(lat, lon)` (e.g. inside a matched compact locality polygon when a merged street
    /// entity contains outlier addresses in an adjacent municipality sharing the same postcode).
    pub fn resolve_house_number_with_spatial_filter<F>(
        &self,
        street_entity_ids: &[i64],
        housenumber: &str,
        street_geoms: &[&Geometry<f64>],
        focus_center: Option<(f64, f64)>,
        preferred_postcodes: &[String],
        mut keep: F,
    ) -> Result<Option<HouseNumberResolution>>
    where
        F: FnMut(f64, f64) -> bool,
    {
        if street_entity_ids.is_empty() {
            return Ok(None);
        }
        let Some(tnum) = parse_leading_int(housenumber).filter(|&n| n > 0 && n <= 99_999) else {
            return Ok(None);
        };
        let mut anchors: Vec<(i64, f64, f64, String)> = Vec::new();
        if self.has_linked_parcels {
            let mut stmt = self.parcels_db().prepare_cached(
                "SELECT from_num_int, lat, lon, postcode FROM parcels
                 WHERE street_entity_id = ?1 AND from_num_int IS NOT NULL
                 LIMIT 2000",
            )?;
            for &sid in street_entity_ids {
                let rows = stmt.query_map(rusqlite::params![sid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for r in rows {
                    let (n, la, lo, pc) = r?;
                    if keep(la, lo) {
                        anchors.push((n, la, lo, pc));
                    }
                }
            }
        }
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT housenumber, lat, lon, postcode FROM addresses
                 WHERE street_entity_id = ?1 LIMIT 2000",
            )?;
            for &sid in street_entity_ids {
                let rows = stmt.query_map(rusqlite::params![sid], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?;
                for r in rows {
                    let (hn, la, lo, pc) = r?;
                    if keep(la, lo) {
                        if let Some(n) = parse_leading_int(&hn) {
                            anchors.push((n, la, lo, pc));
                        }
                    }
                }
            }
        }
        if anchors.is_empty() {
            return Ok(None);
        }
        let pc_anchors: Vec<(i64, f64, f64, String)> = if !preferred_postcodes.is_empty() {
            anchors
                .iter()
                .filter(|(_, _, _, pc)| postcode_matches_any(pc, preferred_postcodes))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let eff_anchors = if !pc_anchors.is_empty() {
            &pc_anchors
        } else {
            &anchors
        };
        let coords = if eff_anchors.len() >= 2 {
            resolve_interpolated_from_anchors(eff_anchors, tnum, street_geoms, focus_center)
                .or_else(|| {
                    // Nearest in-locality anchor within 40 house numbers when bracket/extrap fails
                    eff_anchors
                        .iter()
                        .min_by_key(|(n, _, _, _)| (n - tnum).abs())
                        .filter(|(n, _, _, _)| (n - tnum).abs() <= 40)
                        .map(|(_, la, lo, pc)| (*la, *lo, pc.clone()))
                })
        } else {
            let (n, la, lo, ref pc) = eff_anchors[0];
            if (n - tnum).abs() <= 40 {
                Some((la, lo, pc.clone()))
            } else {
                None
            }
        };
        if let Some((mut lat, mut lon, postcode)) = coords {
            let mut building_snapped = false;
            if let Ok(Some((bla, blo, _d))) = self.snap_to_nearest_building(lat, lon, 45.0) {
                lat = bla;
                lon = blo;
                building_snapped = true;
            }
            return Ok(Some(HouseNumberResolution {
                kind: HouseMatchKind::StreetInterpolated,
                street_entity_id: street_entity_ids[0],
                housenumber: housenumber.to_string(),
                lat,
                lon,
                postcode,
                parcel_id: None,
                apn: None,
                parcel_geom: None,
                building_snapped,
            }));
        }
        Ok(None)
    }

    /// Fallback house-number lookup across geometrically coincident alias streets (e.g. OSM
    /// `6th Avenue` vs OpenAddresses/parcel `Avenue of the Americas`, or `FM 685` vs
    /// `Farm to Market 685`). Verifies collinearity (>= 60% of sampled addresses on the alias
    /// street lie within 85 m of `street_geoms`) so perpendicular cross-streets are rejected.
    pub fn resolve_house_number_via_coincident_alias_streets(
        &self,
        exclude_ids: &[i64],
        housenumber: &str,
        street_geoms: &[&Geometry<f64>],
        focus_center: Option<(f64, f64)>,
        preferred_postcodes: &[String],
    ) -> Result<Option<HouseNumberResolution>> {
        let Some((min_lat, min_lon, max_lat, max_lon)) = polyline_geoms_bbox(street_geoms) else {
            return Ok(None);
        };
        if (max_lat - min_lat) > 0.5 || (max_lon - min_lon) > 0.5 {
            return Ok(None);
        }
        let pad = 0.0012;
        let mut stmt = self.conn.prepare_cached(
            "SELECT entity_id, source, lat, lon FROM entities
             WHERE layer = 9
               AND lat BETWEEN ?1 AND ?2
               AND lon BETWEEN ?3 AND ?4
             LIMIT 1000",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![min_lat - pad, max_lat + pad, min_lon - pad, max_lon + pad],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                ))
            },
        )?;
        let mut near_cands: Vec<(u8, f64, i64)> = Vec::new();
        for r in rows {
            let (eid, src, la, lo) = r?;
            if exclude_ids.contains(&eid) {
                continue;
            }
            if let Some(d) = min_distance_to_polylines(street_geoms, (la, lo)) {
                if d <= 120.0 {
                    // Prioritize OpenAddresses alias streets (source=2) ahead of OSM cross-streets.
                    let prio = if src == 2 { 0 } else { 1 };
                    near_cands.push((prio, d, eid));
                }
            }
        }
        if near_cands.is_empty() {
            return Ok(None);
        }
        near_cands.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        near_cands.truncate(48);

        let mut addr_sample_stmt = self.conn.prepare_cached(
            "SELECT lat, lon FROM addresses WHERE street_entity_id = ?1 LIMIT 12",
        )?;
        let mut alias_ids: Vec<i64> = Vec::new();
        for (_, _, eid) in near_cands {
            let mut pts: Vec<(f64, f64)> = Vec::new();
            let arows = addr_sample_stmt.query_map(rusqlite::params![eid], |r| {
                Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
            })?;
            for ar in arows {
                pts.push(ar?);
            }
            if pts.len() < 2 && self.has_linked_parcels {
                let mut pstmt = self.parcels_db().prepare_cached(
                    "SELECT lat, lon FROM parcels WHERE street_entity_id = ?1 LIMIT 12",
                )?;
                let prows = pstmt.query_map(rusqlite::params![eid], |r| {
                    Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
                })?;
                for pr in prows {
                    pts.push(pr?);
                }
            }
            if pts.len() < 2 {
                continue;
            }
            let aligned = pts
                .iter()
                .filter(|&&(la, lo)| {
                    min_distance_to_polylines(street_geoms, (la, lo)).is_some_and(|d| d <= 85.0)
                })
                .count();
            if aligned * 5 >= pts.len() * 3 {
                alias_ids.push(eid);
            }
        }
        if alias_ids.is_empty() {
            return Ok(None);
        }
        if let Some(hit) = self.resolve_house_number_pooled_with_postcodes(
            &alias_ids,
            housenumber,
            street_geoms,
            focus_center,
            preferred_postcodes,
        )? {
            if min_distance_to_polylines(street_geoms, (hit.lat, hit.lon))
                .is_some_and(|d| d <= 100.0)
            {
                return Ok(Some(hit));
            }
        }
        Ok(None)
    }

    /// Backwards-compatible wrapper over `resolve_house_number`.
    pub fn lookup_address(
        &self,
        street_entity_id: i64,
        housenumber: &str,
    ) -> Result<Option<AddressMatch>> {
        Ok(self.resolve_house_number(street_entity_id, housenumber)?.map(|r| AddressMatch {
            street_entity_id: r.street_entity_id,
            housenumber: r.housenumber,
            lat: r.lat,
            lon: r.lon,
            postcode: r.postcode,
            interpolated: r.kind == HouseMatchKind::StreetInterpolated,
        }))
    }

    /// Resolve WOF hierarchy labels for Pelias response formatting with per-reader hot caching.
    pub fn fetch_wof_labels(&self, wof_ids: &[i64]) -> Result<HashMap<i64, WofLabel>> {
        let mut out = HashMap::new();
        if wof_ids.is_empty() {
            return Ok(out);
        }
        let mut misses: Vec<i64> = Vec::new();
        {
            let cache = self.wof_label_cache.borrow();
            for &id in wof_ids {
                if let Some(entry) = cache.get(&id) {
                    if let Some(lbl) = entry {
                        out.insert(id, lbl.clone());
                    }
                } else if !misses.contains(&id) {
                    misses.push(id);
                }
            }
        }
        if misses.is_empty() {
            return Ok(out);
        }

        let mut fetched: HashMap<i64, WofLabel> = HashMap::new();
        for chunk in misses.chunks(400) {
            let ph = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT wof_id, name, shortcode, layer FROM wof_labels WHERE wof_id IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                Ok(WofLabel {
                    wof_id: r.get(0)?,
                    name: r.get(1)?,
                    shortcode: r.get(2)?,
                    layer: Layer::from_u8(r.get::<_, i64>(3)? as u8),
                })
            })?;
            for r in rows {
                let lbl = r?;
                fetched.insert(lbl.wof_id, lbl);
            }
        }

        let mut cache = self.wof_label_cache.borrow_mut();
        if cache.len() + misses.len() > WOF_LABEL_CACHE_CAP {
            cache.clear();
        }
        for id in misses {
            if let Some(lbl) = fetched.remove(&id) {
                cache.insert(id, Some(lbl.clone()));
                out.insert(id, lbl);
            } else {
                cache.insert(id, None);
            }
        }
        Ok(out)
    }

    /// Run a data-quality audit on the SQLite index (top high-cardinality & wide-footprint terms).
    pub fn audit(&self, db_path: &Path, top_n: usize) -> Result<AuditReport> {
        let db_size_mb = std::fs::metadata(db_path)?.len() as f64 / (1024.0 * 1024.0);
        let total_entities: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM entities", [], |r| r.get(0))?;
        let total_attributes: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM attributes", [], |r| r.get(0))?;
        let total_trigrams: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM trigram_postings",
            [],
            |r| r.get(0),
        )?;
        let total_attr_entity_cells: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM attr_entity_cells",
            [],
            |r| r.get(0),
        )?;
        let total_addresses: i64 =
            self.conn.query_row("SELECT COUNT(*) FROM addresses", [], |r| r.get(0))?;
        let total_parcels: i64 =
            self.parcels_db().query_row("SELECT COUNT(*) FROM parcels", [], |r| r.get(0))?;
        let linked_parcels: i64 = self.parcels_db().query_row(
            "SELECT COUNT(*) FROM parcels WHERE street_entity_id IS NOT NULL",
            [],
            |r| r.get(0),
        )?;

        let mut by_source = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT source, COUNT(*) FROM entities GROUP BY source ORDER BY COUNT(*) DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    Source::from_u8(r.get::<_, i64>(0)? as u8).as_str().to_string(),
                    r.get::<_, i64>(1)?,
                ))
            })?;
            for r in rows {
                by_source.push(r?);
            }
        }

        let mut by_layer = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT layer, COUNT(*) FROM entities GROUP BY layer ORDER BY COUNT(*) DESC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    Layer::from_u8(r.get::<_, i64>(0)? as u8).as_str().to_string(),
                    r.get::<_, i64>(1)?,
                ))
            })?;
            for r in rows {
                by_layer.push(r?);
            }
        }

        let mut top_by_entity_count = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT norm, entity_count, cell_count FROM attributes
                 ORDER BY entity_count DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([top_n as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            for r in rows {
                top_by_entity_count.push(r?);
            }
        }

        let mut top_by_cell_count = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT norm, entity_count, cell_count FROM attributes
                 ORDER BY cell_count DESC, entity_count DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([top_n as i64], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?;
            for r in rows {
                top_by_cell_count.push(r?);
            }
        }

        Ok(AuditReport {
            db_size_mb,
            total_entities,
            total_attributes,
            total_trigrams,
            total_attr_entity_cells,
            total_addresses,
            total_parcels,
            linked_parcels,
            by_source,
            by_layer,
            top_by_entity_count,
            top_by_cell_count,
        })
    }

    /// Indexed `O(k log N)` primary-key lookup against `delta_tombstones(source_id)` in an
    /// `osm_delta.db` overlay. Avoids loading millions of tombstones into per-thread RAM on every
    /// minutely replication swap while filtering deleted OSM records in `< 0.05 ms`.
    pub fn lookup_tombstones(&self, source_ids: &[&str]) -> HashSet<String> {
        let mut out = HashSet::new();
        if source_ids.is_empty() {
            return out;
        }
        let mut unique: Vec<&str> = source_ids
            .iter()
            .copied()
            .filter(|s| !s.is_empty())
            .collect();
        if unique.is_empty() {
            return out;
        }
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(400) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql =
                format!("SELECT source_id FROM delta_tombstones WHERE source_id IN ({placeholders})");
            let Ok(mut stmt) = self.conn.prepare(&sql) else {
                return out;
            };
            if let Ok(rows) =
                stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
                    r.get::<_, String>(0)
                })
            {
                for sid in rows.flatten() {
                    out.insert(sid);
                }
            }
        }
        out
    }
}

/// Clean, deduplicate, and outlier-filter numeric street anchors:
///   1. Reject non-positive or corrupt concatenated house numbers (`<= 0` or `> 99_999`).
///   2. Deduplicate identical numbers (preferring anchor closest to `focus_center`).
///   3. Reject interior triangle-detour spikes (jumping >500m off-street and back) and wild endpoint jumps.
fn clean_sorted_anchors<'a>(
    anchors: &'a [(i64, f64, f64, String)],
    target: i64,
    same_parity_only: bool,
    focus_center: Option<(f64, f64)>,
) -> Vec<&'a (i64, f64, f64, String)> {
    let mut by_num: HashMap<i64, &'a (i64, f64, f64, String)> = HashMap::new();
    for a in anchors {
        if a.0 <= 0 || a.0 > 99_999 {
            continue;
        }
        if same_parity_only && (a.0 & 1) != (target & 1) {
            continue;
        }
        match by_num.get(&a.0) {
            None => {
                by_num.insert(a.0, a);
            }
            Some(prev) => {
                if let Some((fla, flo)) = focus_center {
                    if haversine_meters(a.1, a.2, fla, flo)
                        < haversine_meters(prev.1, prev.2, fla, flo)
                    {
                        by_num.insert(a.0, a);
                    }
                }
            }
        }
    }
    let mut sorted: Vec<&'a (i64, f64, f64, String)> = by_num.into_values().collect();
    if sorted.len() < 2 {
        return sorted;
    }
    sorted.sort_unstable_by_key(|a| a.0);

    if sorted.len() < 3 {
        return sorted;
    }

    sorted
        .iter()
        .enumerate()
        .filter_map(|(i, &a)| {
            // Interior triangle-detour spike check: if going prev -> a -> next detours >800m
            // relative to prev -> next AND both legs exceed 500m, `a` is an off-street outlier
            // (e.g. mis-tagged `320` placed 3km away between `301` and `402`).
            if i > 0 && i + 1 < sorted.len() {
                let prev = sorted[i - 1];
                let next = sorted[i + 1];
                let d_prev = haversine_meters(prev.1, prev.2, a.1, a.2);
                let d_next = haversine_meters(a.1, a.2, next.1, next.2);
                let d_direct = haversine_meters(prev.1, prev.2, next.1, next.2);
                if d_prev.min(d_next) > 500.0 && (d_prev + d_next - d_direct) > 800.0 {
                    return None;
                }
            }
            // Also require at least one nearby numeric neighbor (within index +-2) to sit within
            // plausible street spacing (`15 m/number`, floor `600 m`).
            let lo = i.saturating_sub(2);
            let hi = (i + 2).min(sorted.len() - 1);
            let has_consistent_neighbor = (lo..=hi).any(|j| {
                if j == i {
                    return false;
                }
                let nb = sorted[j];
                let max_d = ((a.0 - nb.0).abs() as f64 * 15.0).max(600.0);
                haversine_meters(a.1, a.2, nb.1, nb.2) <= max_d
            });
            if has_consistent_neighbor {
                Some(a)
            } else {
                None
            }
        })
        .collect()
}

fn find_bracket_interpolation(
    cleaned: &[&(i64, f64, f64, String)],
    target: i64,
    street_geoms: &[&Geometry<f64>],
) -> Option<(i64, f64, f64, String)> {
    if cleaned.len() < 2 {
        return None;
    }
    let pos = cleaned.partition_point(|a| a.0 < target);
    if pos == 0 || pos >= cleaned.len() {
        return None;
    }
    let b = cleaned[pos - 1];
    let a = cleaned[pos];
    let span = a.0 - b.0;
    if span <= 0 || span > 2500 {
        return None;
    }
    let pair_dist = haversine_meters(b.1, b.2, a.1, a.2);
    let max_plausible = ((span as f64) * 15.0).clamp(1_000.0, 4_500.0);
    if pair_dist > max_plausible {
        return None;
    }
    let t = ((target - b.0) as f64) / (span as f64);
    let pc = if !b.3.is_empty() { b.3.clone() } else { a.3.clone() };
    if let Some((pla, plo)) = interpolate_along_polyline(street_geoms, (b.1, b.2), (a.1, a.2), t) {
        return Some((span, pla, plo, pc));
    }
    Some((span, b.1 + t * (a.1 - b.1), b.2 + t * (a.2 - b.2), pc))
}

fn find_capped_extrapolation(
    cleaned: &[&(i64, f64, f64, String)],
    target: i64,
    street_geoms: &[&Geometry<f64>],
) -> Option<(f64, f64, String)> {
    if cleaned.len() < 2 || target <= 0 {
        return None;
    }
    let total_span = (cleaned[cleaned.len() - 1].0 - cleaned[0].0).max(0);
    // Short streets keep strict `<= 250` abstention; long multi-thousand-number arterials
    // (e.g. `3815..17630` queried at `18111`) allow up to `min(total_span / 8, 800)`.
    let max_delta = 250.max((total_span / 8).min(800));
    let pos = cleaned.partition_point(|a| a.0 < target);
    let snap_if_close = |la: f64, lo: f64| -> (f64, f64) {
        let mut best: Option<(f64, (f64, f64))> = None;
        for &g in street_geoms {
            let lines: Vec<&LineString<f64>> = match g {
                Geometry::LineString(ls) => vec![ls],
                Geometry::MultiLineString(mls) => mls.0.iter().collect(),
                _ => continue,
            };
            for ls in lines {
                if let Some((s, d, _)) = project_point_on_linestring(ls, (la, lo)) {
                    if d <= 150.0 {
                        if let Some((pla, plo, _, _)) = point_at_arc_length(ls, s) {
                            if best.is_none_or(|(bd, _)| d < bd) {
                                best = Some((d, (pla, plo)));
                            }
                        }
                    }
                }
            }
        }
        best.map(|(_, pt)| pt).unwrap_or((la, lo))
    };
    if pos == 0 {
        // Use a wider baseline (up to 8 anchors from the start) for stable slope estimation.
        let a = cleaned[0];
        let ref_idx = cleaned.len().min(8) - 1;
        let b = cleaned[ref_idx];
        let delta = a.0 - target;
        let span = b.0 - a.0;
        if delta > 0 && delta <= max_delta && span > 0 && span <= 4_000 {
            let step_dist = haversine_meters(a.1, a.2, b.1, b.2);
            let frac = (delta as f64) / (span as f64);
            let extrap_m = step_dist * frac;
            if extrap_m <= 750.0 || (extrap_m <= 1_500.0 && delta <= total_span / 4) {
                let eff_frac = if extrap_m > 600.0 {
                    frac * (600.0 / extrap_m)
                } else {
                    frac
                };
                let (la, lo) = snap_if_close(a.1 - eff_frac * (b.1 - a.1), a.2 - eff_frac * (b.2 - a.2));
                return Some((la, lo, a.3.clone()));
            }
        }
    } else if pos == cleaned.len() {
        let b = cleaned[cleaned.len() - 1];
        let ref_idx = cleaned.len().saturating_sub(8);
        let a = cleaned[ref_idx];
        let delta = target - b.0;
        let span = b.0 - a.0;
        if delta > 0 && delta <= max_delta && span > 0 && span <= 4_000 {
            let step_dist = haversine_meters(a.1, a.2, b.1, b.2);
            let frac = (delta as f64) / (span as f64);
            let extrap_m = step_dist * frac;
            if extrap_m <= 750.0 || (extrap_m <= 1_500.0 && delta <= total_span / 4) {
                let eff_frac = if extrap_m > 600.0 {
                    frac * (600.0 / extrap_m)
                } else {
                    frac
                };
                let (la, lo) = snap_if_close(b.1 + eff_frac * (b.1 - a.1), b.2 + eff_frac * (b.2 - a.2));
                return Some((la, lo, b.3.clone()));
            }
        }
    }
    None
}

/// Outlier-filtered, along-polyline street-number interpolation with parity-aware bracketing
/// prioritized ahead of capped short-range endpoint extrapolation.
fn resolve_interpolated_from_anchors(
    anchors: &[(i64, f64, f64, String)],
    target: i64,
    street_geoms: &[&Geometry<f64>],
    focus_center: Option<(f64, f64)>,
) -> Option<(f64, f64, String)> {
    if target <= 0 || target > 99_999 {
        return None;
    }
    let same_clean = clean_sorted_anchors(anchors, target, true, focus_center);
    let any_clean = clean_sorted_anchors(anchors, target, false, focus_center);

    let same_br = find_bracket_interpolation(&same_clean, target, street_geoms);
    let any_br = find_bracket_interpolation(&any_clean, target, street_geoms);

    // 1. Bracketing interpolation ALWAYS beats endpoint extrapolation.
    //    Prefer same-parity bracketing unless mixed-parity offers a dramatically tighter bracket
    //    across the street (e.g. span 4 vs span 100 or same-parity doesn't bracket at all).
    match (same_br, any_br) {
        (Some((s_span, sla, slo, spc)), Some((a_span, ala, alo, apc))) => {
            if s_span <= 60 || s_span <= a_span * 2 {
                return Some((sla, slo, spc));
            } else {
                return Some((ala, alo, apc));
            }
        }
        (Some((_, sla, slo, spc)), None) => return Some((sla, slo, spc)),
        (None, Some((_, ala, alo, apc))) => return Some((ala, alo, apc)),
        (None, None) => {}
    }

    // 2. Last resort: capped short-range endpoint extrapolation along the street.
    find_capped_extrapolation(&same_clean, target, street_geoms)
        .or_else(|| find_capped_extrapolation(&any_clean, target, street_geoms))
}

/// Project two anchor points onto the street's WKB polyline(s) and interpolate along its curve
/// while preserving the interpolated signed perpendicular house-setback offset (keeps houses on
/// the right side of straight and curved streets instead of collapsing them onto the centerline).
fn interpolate_along_polyline(
    geoms: &[&Geometry<f64>],
    p1: (f64, f64),
    p2: (f64, f64),
    t: f64,
) -> Option<(f64, f64)> {
    if geoms.is_empty() {
        return None;
    }
    let chord_m = haversine_meters(p1.0, p1.1, p2.0, p2.1);
    let mut best: Option<(f64, (f64, f64))> = None;
    for &g in geoms {
        let lines: Vec<&LineString<f64>> = match g {
            Geometry::LineString(ls) => vec![ls],
            Geometry::MultiLineString(mls) => mls.0.iter().collect(),
            _ => continue,
        };
        for ls in lines {
            if ls.0.len() < 2 {
                continue;
            }
            let Some((s1, d1, perp1)) = project_point_on_linestring(ls, p1) else {
                continue;
            };
            let Some((s2, d2, perp2)) = project_point_on_linestring(ls, p2) else {
                continue;
            };
            if d1 > 120.0 || d2 > 120.0 {
                continue;
            }
            // Ensure the polyline actually spans between the two anchors (neither collapsed at a stub end).
            if chord_m > 5.0 && (s2 - s1).abs() < 0.5 * chord_m {
                continue;
            }
            let target_s = s1 + t * (s2 - s1);
            if let Some((q_lat, q_lon, nx, ny)) = point_at_arc_length(ls, target_s) {
                let perp_t = ((1.0 - t) * perp1 + t * perp2).clamp(-80.0, 80.0);
                let m_per_deg_lat = 111_132.95;
                let m_per_deg_lon = 111_319.49 * q_lat.to_radians().cos().abs().max(0.2);
                let out_lat = q_lat + (perp_t * ny) / m_per_deg_lat;
                let out_lon = q_lon + (perp_t * nx) / m_per_deg_lon;
                let cost = d1 + d2;
                if best.is_none_or(|(bc, _)| cost < bc) {
                    best = Some((cost, (out_lat, out_lon)));
                }
            }
        }
    }
    best.map(|(_, pt)| pt)
}

/// Returns `(arc_length_m, distance_m, signed_perp_offset_m)` for `p` projected onto `ls`.
fn project_point_on_linestring(ls: &LineString<f64>, p: (f64, f64)) -> Option<(f64, f64, f64)> {
    let m_per_deg_lat = 111_132.95;
    let m_per_deg_lon = 111_319.49 * p.0.to_radians().cos().abs().max(0.2);
    let mut cum_s = 0.0f64;
    let mut best_s = 0.0f64;
    let mut best_d = f64::INFINITY;
    let mut best_perp = 0.0f64;

    for w in ls.0.windows(2) {
        let a: Coord<f64> = w[0];
        let b: Coord<f64> = w[1];
        let east_m = (b.x - a.x) * m_per_deg_lon;
        let north_m = (b.y - a.y) * m_per_deg_lat;
        let seg_len = (east_m * east_m + north_m * north_m).sqrt();
        if seg_len < 1e-3 {
            continue;
        }
        let pe_a = (p.1 - a.x) * m_per_deg_lon;
        let pn_a = (p.0 - a.y) * m_per_deg_lat;
        let proj_t = ((pe_a * east_m + pn_a * north_m) / (seg_len * seg_len)).clamp(0.0, 1.0);
        let q_lat = a.y + proj_t * (b.y - a.y);
        let q_lon = a.x + proj_t * (b.x - a.x);
        let d = haversine_meters(p.0, p.1, q_lat, q_lon);
        if d < best_d {
            let tx = east_m / seg_len;
            let ty = north_m / seg_len;
            let nx = -ty;
            let ny = tx;
            let off_e = (p.1 - q_lon) * m_per_deg_lon;
            let off_n = (p.0 - q_lat) * m_per_deg_lat;
            best_d = d;
            best_s = cum_s + proj_t * seg_len;
            best_perp = off_e * nx + off_n * ny;
        }
        cum_s += seg_len;
    }
    if best_d.is_finite() {
        Some((best_s, best_d, best_perp))
    } else {
        None
    }
}

/// Returns `(lat, lon, unit_left_normal_east, unit_left_normal_north)` at `target_s` meters along `ls`.
fn point_at_arc_length(ls: &LineString<f64>, target_s: f64) -> Option<(f64, f64, f64, f64)> {
    let mut cum_s = 0.0f64;
    let mut last_valid = None;
    for w in ls.0.windows(2) {
        let a = w[0];
        let b = w[1];
        let m_per_deg_lat = 111_132.95;
        let m_per_deg_lon = 111_319.49 * ((a.y + b.y) * 0.5).to_radians().cos().abs().max(0.2);
        let east_m = (b.x - a.x) * m_per_deg_lon;
        let north_m = (b.y - a.y) * m_per_deg_lat;
        let seg_len = (east_m * east_m + north_m * north_m).sqrt();
        if seg_len < 1e-3 {
            continue;
        }
        let nx = -(north_m / seg_len);
        let ny = east_m / seg_len;
        if target_s <= cum_s + seg_len {
            let frac = ((target_s - cum_s) / seg_len).clamp(0.0, 1.0);
            return Some((
                a.y + frac * (b.y - a.y),
                a.x + frac * (b.x - a.x),
                nx,
                ny,
            ));
        }
        last_valid = Some((b.y, b.x, nx, ny));
        cum_s += seg_len;
    }
    last_valid
}

fn polyline_geoms_bbox(geoms: &[&Geometry<f64>]) -> Option<(f64, f64, f64, f64)> {
    let mut min_lat = f64::INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut found = false;
    for &g in geoms {
        let lines: Vec<&LineString<f64>> = match g {
            Geometry::LineString(ls) => vec![ls],
            Geometry::MultiLineString(mls) => mls.0.iter().collect(),
            _ => continue,
        };
        for ls in lines {
            for c in &ls.0 {
                if c.y.is_finite() && c.x.is_finite() {
                    min_lat = min_lat.min(c.y);
                    min_lon = min_lon.min(c.x);
                    max_lat = max_lat.max(c.y);
                    max_lon = max_lon.max(c.x);
                    found = true;
                }
            }
        }
    }
    found.then_some((min_lat, min_lon, max_lat, max_lon))
}

fn min_distance_to_polylines(geoms: &[&Geometry<f64>], p: (f64, f64)) -> Option<f64> {
    let mut best = f64::INFINITY;
    for &g in geoms {
        let lines: Vec<&LineString<f64>> = match g {
            Geometry::LineString(ls) => vec![ls],
            Geometry::MultiLineString(mls) => mls.0.iter().collect(),
            _ => continue,
        };
        for ls in lines {
            if ls.0.len() < 2 {
                continue;
            }
            if let Some((_, d, _)) = project_point_on_linestring(ls, p) {
                if d < best {
                    best = d;
                }
            }
        }
    }
    best.is_finite().then_some(best)
}

fn map_attr_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<AttributeRow> {
    let fp_bytes: Vec<u8> = r.get(4)?;
    let footprint = S2Footprint::from_bytes(&fp_bytes).unwrap_or_else(|_| S2Footprint::empty());
    Ok(AttributeRow {
        attr_id: r.get::<_, i64>(0)? as u32,
        norm: r.get(1)?,
        idf: r.get(2)?,
        entity_count: r.get::<_, i64>(3)? as u32,
        footprint,
    })
}

/// Compute the exclusive lexicographic upper bound for a UTF-8 ASCII prefix scan (`"miss"` -> `"mist"`).
fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < 0x7f {
            bytes.push(last + 1);
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

/// Compact alphanumeric postcode comparison (`"47-330"` == `"47330"`, `"1012 LG"` == `"1012lg"`,
/// `"2160"` == `"2160"`, `"94112-1234"` matches `"94112"`).
fn postcode_matches_any(stored_pc: &str, preferred: &[String]) -> bool {
    let stripped = stored_pc
        .split_once('-')
        .and_then(|(pfx, rest)| {
            if (1..=2).contains(&pfx.len())
                && pfx.bytes().all(|b| b.is_ascii_alphabetic())
                && rest.len() >= 4
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                Some(rest)
            } else {
                None
            }
        })
        .unwrap_or(stored_pc);
    let compact: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if compact.len() < 4 {
        return false;
    }
    preferred.iter().any(|p| {
        compact == *p
            || (p.len() == 5 && compact.len() > 5 && compact.starts_with(p.as_str()))
            || (compact.len() == 5 && p.len() > 5 && p.starts_with(compact.as_str()))
    })
}
