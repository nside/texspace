use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use geo::{Coord, Geometry, MultiPoint, Point};
use rayon::prelude::*;
use rusqlite::{params, Connection};
use s2rst::s2::{CellId, LatLng, Level};
use serde::{Deserialize, Serialize};
use texspace_ingest::{Layer, RawAddress, RawBuilding, RawEntity, RawParcel, Source};
use texspace_spatial::wkb::encode_wkb;
use texspace_spatial::{
    cell_to_sqlite_i64, cover_geo_geometry, cover_point, haversine_meters, Footprint, S2Footprint,
};
use texspace_text::{
    encode_roaring, has_non_latin_script, normalize_attribute, romanize_to_latin_variants,
    strip_directional_affix, TrigramIndexBuilder,
};
use tracing::info;

use crate::schema::{
    apply_build_pragmas, create_buildings_only_tables, create_parcels_only_tables, create_tables,
    finalize_build, finalize_buildings_build, finalize_parcels_build, SCHEMA_VERSION,
};

#[derive(Clone, Debug)]
pub struct BuildConfig {
    /// Maximum S2 cells per regular entity (streets, venues, localities).
    pub max_entity_cells: usize,
    /// Maximum S2 cells for large admin regions/counties.
    pub max_region_cells: usize,
    /// Maximum S2 cells stored for any single attribute footprint (adaptive coarsening cap).
    pub max_attr_cells: usize,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            max_entity_cells: 24,
            max_region_cells: 64,
            max_attr_cells: 512,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParcelBuildReport {
    pub parcels: usize,
    pub parcels_linked: usize,
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildingBuildReport {
    pub buildings: usize,
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildReport {
    pub entities: usize,
    pub attributes: usize,
    pub trigrams: usize,
    pub attr_entity_cells: usize,
    pub addresses: usize,
    pub parcels: usize,
    pub parcels_linked: usize,
    pub db_size_bytes: u64,
    pub elapsed_secs: f64,
}

pub struct IndexBuilder {
    config: BuildConfig,
}

impl IndexBuilder {
    pub fn new(config: BuildConfig) -> Self {
        Self { config }
    }

    pub fn build(
        &self,
        out_path: &Path,
        mut entities: Vec<RawEntity>,
        addresses: Vec<RawAddress>,
        parcels: Vec<RawParcel>,
    ) -> Result<BuildReport> {
        let t0 = Instant::now();
        if out_path.exists() {
            std::fs::remove_file(out_path)
                .with_context(|| format!("removing existing {}", out_path.display()))?;
        }
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // 1. Collect address points per normalized postcode to enrich point-only WOF postalcodes,
        //    and also link addresses to street entities (creating synthetic street entities if needed).
        let mut postcode_points: HashMap<String, Vec<(f64, f64)>> = HashMap::new();
        for addr in &addresses {
            let pc = normalize_attribute(&addr.postcode);
            if pc.len() == 5 && pc.chars().all(|c| c.is_ascii_digit()) {
                postcode_points
                    .entry(pc)
                    .or_default()
                    .push((addr.lat, addr.lon));
            }
        }

        // Index existing street entities by (street_norm, S2 level-10 tile) AND by street_norm alone.
        let mut street_by_tile: StreetTileIndex = HashMap::new();
        let mut street_by_name: StreetNameIndex = HashMap::new();
        for (idx, ent) in entities.iter().enumerate() {
            if ent.layer == Layer::Street {
                let eid = (idx + 1) as i64;
                let tile = CellId::from_lat_lng(&LatLng::from_degrees(ent.lat, ent.lon))
                    .parent_at_level(Level::new(10))
                    .0;
                for attr in &ent.attributes {
                    street_by_tile
                        .entry((attr.clone(), tile))
                        .or_default()
                        .push((eid, ent.lat, ent.lon));
                    street_by_name
                        .entry(attr.clone())
                        .or_default()
                        .push((eid, ent.lat, ent.lon));
                }
            }
        }

        // Link each RawAddress to nearest street entity; collect unmatched addresses to synthesize streets.
        // Track input sequence `seq` so deterministic dedup always prefers non-empty postcodes first
        // and earlier authoritative government feeds over secondary OSM/Overture rows.
        let mut linked_addresses: Vec<(i64, String, f64, f64, String, u32)> =
            Vec::with_capacity(addresses.len());
        let mut unmatched_by_street_tile: HashMap<(String, u64), Vec<(RawAddress, u32)>> =
            HashMap::new();

        for (idx, addr) in addresses.into_iter().enumerate() {
            let seq = idx as u32;
            let tile = CellId::from_lat_lng(&LatLng::from_degrees(addr.lat, addr.lon))
                .parent_at_level(Level::new(10))
                .0;
            let best_street = find_nearest_street(
                &addr.street_norm,
                tile,
                addr.lat,
                addr.lon,
                &street_by_tile,
                &street_by_name,
            );
            if let Some(sid) = best_street {
                linked_addresses
                    .push((sid, addr.housenumber, addr.lat, addr.lon, addr.postcode, seq));
            } else {
                unmatched_by_street_tile
                    .entry((addr.street_norm.clone(), tile))
                    .or_default()
                    .push((addr, seq));
            }
        }

        // Create lightweight synthetic street entities for any unmatched OA streets so exact
        // address lookups work even in WOF+OA-only ablation builds.
        if !unmatched_by_street_tile.is_empty() {
            info!(
                synthetic_streets = unmatched_by_street_tile.len(),
                "synthesizing street entities for unmatched OpenAddresses streets"
            );
            for ((st_norm, _tile), group) in unmatched_by_street_tile {
                let eid = (entities.len() + 1) as i64;
                let display = group[0].0.street_display.clone();
                let mut sum_lat = 0.0;
                let mut sum_lon = 0.0;
                let mut pts = Vec::with_capacity(group.len().min(64));
                let step = (group.len() / 64).max(1);
                for (i, (a, _)) in group.iter().enumerate() {
                    sum_lat += a.lat;
                    sum_lon += a.lon;
                    if i % step == 0 {
                        pts.push(Point::from(Coord { x: a.lon, y: a.lat }));
                    }
                }
                let clat = sum_lat / (group.len() as f64);
                let clon = sum_lon / (group.len() as f64);
                for (a, seq) in group {
                    linked_addresses.push((eid, a.housenumber, a.lat, a.lon, a.postcode, seq));
                }
                entities.push(RawEntity {
                    source: Source::OpenAddresses,
                    layer: Layer::Street,
                    source_id: format!("oa:street:{eid}"),
                    name: display,
                    shortcode: String::new(),
                    lat: clat,
                    lon: clon,
                    popularity: 0.30,
                    attributes: vec![st_norm.clone()],
                    parents: Vec::new(),
                    geometry: Geometry::MultiPoint(MultiPoint::new(pts)),
                    point_radius_m: 150.0,
                });
                street_by_tile
                    .entry((st_norm.clone(), _tile))
                    .or_default()
                    .push((eid, clat, clon));
                street_by_name
                    .entry(st_norm)
                    .or_default()
                    .push((eid, clat, clon));
            }
        }

        // Link parcels to street entities when situs street is present (and encode WKB in parallel).
        struct PreparedParcel {
            apn_norm: String,
            apn_display: String,
            street_entity_id: Option<i64>,
            from_number: String,
            to_number: String,
            from_num_int: Option<i64>,
            to_num_int: Option<i64>,
            lat: f64,
            lon: f64,
            postcode: String,
            geom_wkb: Vec<u8>,
        }

        let prepared_parcels: Vec<PreparedParcel> = parcels
            .par_iter()
            .map(|p| {
                let sid = p.street_norm.as_deref().and_then(|sn| {
                    let tile = CellId::from_lat_lng(&LatLng::from_degrees(p.lat, p.lon))
                        .parent_at_level(Level::new(10))
                        .0;
                    find_nearest_street(sn, tile, p.lat, p.lon, &street_by_tile, &street_by_name)
                });
                let from_s = p.from_number.clone().unwrap_or_default();
                let to_s = p.to_number.clone().unwrap_or_else(|| from_s.clone());
                let from_int = parse_leading_int(&from_s);
                let to_int = parse_leading_int(&to_s).or(from_int);
                let (lo_int, hi_int) = match (from_int, to_int) {
                    (Some(a), Some(b)) => (Some(a.min(b)), Some(a.max(b))),
                    other => other,
                };
                PreparedParcel {
                    apn_norm: p.apn_norm.clone(),
                    apn_display: p.apn_display.clone(),
                    street_entity_id: sid,
                    from_number: from_s,
                    to_number: to_s,
                    from_num_int: lo_int,
                    to_num_int: hi_int,
                    lat: p.lat,
                    lon: p.lon,
                    postcode: p.postcode.clone(),
                    geom_wkb: encode_wkb(&p.geometry),
                }
            })
            .collect();
        let parcels_count = prepared_parcels.len();
        let parcels_linked = prepared_parcels
            .iter()
            .filter(|p| p.street_entity_id.is_some())
            .count();

        let total_entities = entities.len();
        info!(
            total_entities,
            linked_addresses = linked_addresses.len(),
            parcels = parcels_count,
            parcels_linked,
            "computing S2 entity footprints in parallel"
        );

        // 2. Compute S2 footprints for all entities in parallel.
        let entity_footprints: Vec<S2Footprint> = entities
            .par_iter()
            .map(|ent| {
                let max_cells = match ent.layer {
                    Layer::Country | Layer::Region | Layer::County => self.config.max_region_cells,
                    _ => self.config.max_entity_cells,
                };
                let mut fp = cover_geo_geometry(&ent.geometry, ent.point_radius_m, max_cells);

                // Enrich point-only WOF postalcodes with OA/OSM address points sharing that ZIP!
                if ent.layer == Layer::PostalCode && matches!(ent.geometry, Geometry::Point(_)) {
                    if let Some(first_attr) = ent.attributes.first() {
                        if let Some(pts) = postcode_points.get(first_attr) {
                            let step = (pts.len() / 128).max(1);
                            let mut cells: Vec<u64> = fp.cells().to_vec();
                            for &(la, lo) in pts.iter().step_by(step) {
                                let cid = CellId::from_lat_lng(&LatLng::from_degrees(la, lo))
                                    .parent_at_level(Level::new(14))
                                    .0;
                                cells.push(cid);
                            }
                            fp = S2Footprint::from_raw_cells(cells);
                            fp.coarsen_to_max_cells(max_cells);
                        }
                    }
                }

                if fp.is_empty() {
                    fp = cover_point(ent.lat, ent.lon, ent.point_radius_m, 4);
                }
                fp
            })
            .collect();

        // 3. Invert entity -> attributes into attribute -> Vec<entity_idx>.
        let mut attr_to_entities: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, ent) in entities.iter().enumerate() {
            for attr in &ent.attributes {
                attr_to_entities.entry(attr.clone()).or_default().push(idx);
            }
            if has_non_latin_script(&ent.name) {
                for rom in romanize_to_latin_variants(&ent.name) {
                    if !ent.attributes.iter().any(|a| a == &rom) {
                        attr_to_entities.entry(rom).or_default().push(idx);
                    }
                }
            }
        }

        // Assign deterministic length-first sorted attr_ids (1..=M) so short canonical names
        // ("berlin", "london", "tokyo") always precede long multi-word POI phrases inside
        // trigram posting lists and never get crowded out during fuzzy candidate truncation.
        let mut attr_list: Vec<(String, Vec<usize>)> = attr_to_entities.into_iter().collect();
        attr_list.sort_unstable_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));

        info!(
            distinct_attributes = attr_list.len(),
            "building unioned S2 attribute footprints in parallel"
        );

        // 4. Build unioned S2Footprint per attribute in parallel.
        struct BuiltAttr {
            attr_id: u32,
            norm: String,
            idf: f64,
            entity_count: usize,
            footprint: S2Footprint,
        }

        let max_attr_cells = self.config.max_attr_cells;
        let built_attrs: Vec<BuiltAttr> = attr_list
            .par_iter()
            .enumerate()
            .map(|(i, (norm, e_idxs))| {
                let attr_id = (i + 1) as u32;
                let mut raw_cells = Vec::new();
                for &e_idx in e_idxs {
                    raw_cells.extend_from_slice(entity_footprints[e_idx].cells());
                }
                let mut fp = S2Footprint::from_raw_cells(raw_cells);
                fp.coarsen_to_max_cells(max_attr_cells);
                let entity_count = e_idxs.len();
                let idf = ((total_entities as f64 + 1.0) / (entity_count as f64 + 1.0))
                    .ln()
                    .max(0.1);
                BuiltAttr {
                    attr_id,
                    norm: norm.clone(),
                    idf,
                    entity_count,
                    footprint: fp,
                }
            })
            .collect();

        // 5. Build trigram RoaringBitmap postings.
        info!("building trigram RoaringBitmap postings");
        let mut tri_builder = TrigramIndexBuilder::new();
        for a in &built_attrs {
            tri_builder.insert(a.attr_id, &a.norm);
        }
        let trigram_entries = tri_builder.into_sorted_entries();

        // 6. Build and pre-sort `attr_entity_cells` in PK order `(attr_id, signed_cell_id, entity_id)`
        //    so WITHOUT ROWID B-tree insertion is sequential and dense.
        info!("building and sorting attr_entity_cells");
        let mut cell_rows: Vec<(u32, i64, i64)> = attr_list
            .par_iter()
            .enumerate()
            .flat_map_iter(|(i, (_norm, e_idxs))| {
                let attr_id = (i + 1) as u32;
                let fps = &entity_footprints;
                e_idxs.iter().flat_map(move |&e_idx| {
                    let eid = (e_idx + 1) as i64;
                    fps[e_idx]
                        .cells()
                        .iter()
                        .map(move |&raw_cell| (attr_id, cell_to_sqlite_i64(raw_cell), eid))
                })
            })
            .collect();
        cell_rows.par_sort_unstable();
        cell_rows.dedup();

        // Pre-sort addresses in PK order `(street_entity_id, housenumber, input_seq)` so earlier
        // authoritative feeds always keep their primary rooftop coordinates. When a primary row
        // has an empty postcode, backfill it from a co-located duplicate (<= 250 m) rather than
        // replacing the primary coordinate with a secondary OSM node.
        linked_addresses.par_sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.5.cmp(&b.5))
        });
        let mut deduped_addrs: Vec<(i64, String, f64, f64, String, u32)> =
            Vec::with_capacity(linked_addresses.len());
        for row in linked_addresses {
            if let Some(prev) = deduped_addrs.last_mut() {
                if prev.0 == row.0 && prev.1 == row.1 {
                    if prev.4.is_empty()
                        && !row.4.is_empty()
                        && texspace_spatial::haversine_meters(prev.2, prev.3, row.2, row.3)
                            <= 250.0
                    {
                        prev.4 = row.4;
                    }
                    continue;
                }
            }
            deduped_addrs.push(row);
        }
        linked_addresses = deduped_addrs;

        // 7. Write everything into a single SQLite database inside one bulk transaction.
        info!(path = %out_path.display(), "writing SQLite index");
        let mut conn = Connection::open(out_path)
            .with_context(|| format!("creating SQLite index {}", out_path.display()))?;
        apply_build_pragmas(&conn)?;
        create_tables(&conn)?;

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
                    let bytes = encode_roaring(bm);
                    stmt.execute(params![*gram as i64, bytes])?;
                }
            }

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO attr_entity_cells (attr_id, cell_id, entity_id) VALUES (?1, ?2, ?3)",
                )?;
                for &(attr_id, cell_id, eid) in &cell_rows {
                    stmt.execute(params![attr_id as i64, cell_id, eid])?;
                }
            }

            {
                let mut ent_stmt = tx.prepare(
                    "INSERT INTO entities (entity_id, source, layer, source_id, name, lat, lon, popularity, parents, geom_wkb)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                let mut wof_stmt = tx.prepare(
                    "INSERT OR REPLACE INTO wof_labels (wof_id, name, shortcode, layer)
                     VALUES (?1, ?2, ?3, ?4)",
                )?;

                for (idx, ent) in entities.iter().enumerate() {
                    let eid = (idx + 1) as i64;
                    let parents_bytes = encode_i64_vec(&ent.parents);
                    let geom_wkb = encode_wkb(&ent.geometry);
                    ent_stmt.execute(params![
                        eid,
                        ent.source as u8 as i64,
                        ent.layer as u8 as i64,
                        &ent.source_id,
                        &ent.name,
                        ent.lat,
                        ent.lon,
                        ent.popularity,
                        parents_bytes,
                        geom_wkb,
                    ])?;

                    if ent.source == Source::Wof {
                        if let Some(wid_str) = ent.source_id.strip_prefix("wof:") {
                            if let Ok(wid) = wid_str.parse::<i64>() {
                                wof_stmt.execute(params![
                                    wid,
                                    &ent.name,
                                    &ent.shortcode,
                                    ent.layer as u8 as i64
                                ])?;
                            }
                        }
                    }
                }
            }

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO addresses (street_entity_id, housenumber, lat, lon, postcode)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for (sid, hn, lat, lon, pc, _) in &linked_addresses {
                    stmt.execute(params![sid, hn, lat, lon, pc])?;
                }
            }

            {
                let mut stmt = tx.prepare(
                    "INSERT INTO parcels (parcel_id, apn_norm, apn_display, street_entity_id, from_number, to_number, from_num_int, to_num_int, lat, lon, postcode, geom_wkb)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?;
                for (idx, p) in prepared_parcels.iter().enumerate() {
                    let pid = (idx + 1) as i64;
                    stmt.execute(params![
                        pid,
                        &p.apn_norm,
                        &p.apn_display,
                        p.street_entity_id,
                        &p.from_number,
                        &p.to_number,
                        p.from_num_int,
                        p.to_num_int,
                        p.lat,
                        p.lon,
                        &p.postcode,
                        &p.geom_wkb,
                    ])?;
                }
            }

            {
                // Populate compact `admin_attrs` table (~50 KB/shard) with ALL primary + dual-script
                // attributes of administrative divisions and major landmarks so Router v3 captures
                // global prominence & multilingual aliases (`"tokyo"` for `"東京都"`) in milliseconds.
                let mut admin_map: HashMap<&str, (u8, f64)> = HashMap::new();
                for ent in &entities {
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
                    let keep = matches!(
                        ent.layer,
                        Layer::Country
                            | Layer::Region
                            | Layer::County
                            | Layer::Locality
                            | Layer::Macrohood
                    ) || (matches!(ent.layer, Layer::Landmark | Layer::Campus)
                        && ent.popularity >= 0.65)
                        || is_routable_airport;
                    if !keep {
                        continue;
                    }
                    let lyr = ent.layer as u8;
                    let rank_key = |l: u8, p: f64| -> f64 {
                        match l {
                            0 => (p * 0.5 + 0.50).min(1.0),
                            1 => (p * 0.55 + 0.42).min(1.0),
                            3 => (p * 0.70 + 0.25).min(1.0),
                            2 | 4 => (p * 0.65 + 0.15).min(1.0),
                            _ => (p * 0.75).min(0.90),
                        }
                    };
                    let new_score = rank_key(lyr, ent.popularity);
                    for attr in &ent.attributes {
                        if attr.chars().count() < 2 {
                            continue;
                        }
                        admin_map
                            .entry(attr.as_str())
                            .and_modify(|cur| {
                                if new_score > rank_key(cur.0, cur.1) {
                                    *cur = (lyr, ent.popularity);
                                }
                            })
                            .or_insert((lyr, ent.popularity));
                    }
                }
                let mut admin_rows: Vec<(&str, u8, f64)> =
                    admin_map.into_iter().map(|(k, (l, p))| (k, l, p)).collect();
                admin_rows.sort_unstable_by(|a, b| a.0.cmp(b.0));
                let mut stmt = tx.prepare(
                    "INSERT INTO admin_attrs (norm, layer, pop) VALUES (?1, ?2, ?3)",
                )?;
                for (norm, lyr, pop) in admin_rows {
                    stmt.execute(params![norm, lyr as i64, pop])?;
                }
            }

            {
                let (mut min_lat, mut min_lon, mut max_lat, mut max_lon) =
                    (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
                for ent in &entities {
                    // Use non-country/region points so shard bbox reflects its actual local coverage.
                    if !matches!(ent.layer, Layer::Country | Layer::Region) {
                        min_lat = min_lat.min(ent.lat);
                        min_lon = min_lon.min(ent.lon);
                        max_lat = max_lat.max(ent.lat);
                        max_lon = max_lon.max(ent.lon);
                    }
                }
                if !min_lat.is_finite() {
                    for ent in &entities {
                        min_lat = min_lat.min(ent.lat);
                        min_lon = min_lon.min(ent.lon);
                        max_lat = max_lat.max(ent.lat);
                        max_lon = max_lon.max(ent.lon);
                    }
                }
                let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
                stmt.execute(params!["schema_version", SCHEMA_VERSION])?;
                stmt.execute(params!["entities", total_entities.to_string()])?;
                stmt.execute(params!["attributes", built_attrs.len().to_string()])?;
                stmt.execute(params!["trigrams", trigram_entries.len().to_string()])?;
                stmt.execute(params!["attr_entity_cells", cell_rows.len().to_string()])?;
                stmt.execute(params!["addresses", linked_addresses.len().to_string()])?;
                stmt.execute(params!["parcels", parcels_count.to_string()])?;
                stmt.execute(params!["parcels_linked", parcels_linked.to_string()])?;
                if min_lat.is_finite() {
                    stmt.execute(params!["min_lat", min_lat.to_string()])?;
                    stmt.execute(params!["min_lon", min_lon.to_string()])?;
                    stmt.execute(params!["max_lat", max_lat.to_string()])?;
                    stmt.execute(params!["max_lon", max_lon.to_string()])?;
                }
            }

            tx.commit()?;
        }

        info!("creating secondary indexes and analyzing SQLite DB");
        finalize_build(&conn)?;
        drop(conn);

        let db_size_bytes = std::fs::metadata(out_path)?.len();
        let report = BuildReport {
            entities: total_entities,
            attributes: built_attrs.len(),
            trigrams: trigram_entries.len(),
            attr_entity_cells: cell_rows.len(),
            addresses: linked_addresses.len(),
            parcels: parcels_count,
            parcels_linked,
            db_size_bytes,
            elapsed_secs: t0.elapsed().as_secs_f64(),
        };
        info!(?report, "SQLite index build complete");
        Ok(report)
    }

    /// Build a vertically partitioned `parcels.db` linked against street entities in an existing
    /// `core.db` — allows adding or refreshing county/state parcels in seconds without rebuilding
    /// the core OSM + WOF + GeoNames search index.
    pub fn build_parcels_db(
        core_path: &Path,
        out_parcels_path: &Path,
        parcels: Vec<RawParcel>,
    ) -> Result<ParcelBuildReport> {
        let t0 = Instant::now();
        if out_parcels_path.exists() {
            std::fs::remove_file(out_parcels_path)
                .with_context(|| format!("removing existing {}", out_parcels_path.display()))?;
        }
        if let Some(parent) = out_parcels_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // Load street entities from `core.db` to link parcel situs streets -> `street_entity_id`.
        let core = Connection::open_with_flags(
            core_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("opening core.db {}", core_path.display()))?;

        let mut street_by_tile: StreetTileIndex = HashMap::new();
        let mut street_by_name: StreetNameIndex = HashMap::new();
        {
            let mut stmt = core.prepare(
                "SELECT entity_id, name, lat, lon FROM entities WHERE layer = ?1",
            )?;
            let rows = stmt.query_map([Layer::Street as u8 as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                ))
            })?;
            for row in rows {
                let (eid, name, lat, lon) = row?;
                let norm = normalize_attribute(&name);
                if norm.is_empty() {
                    continue;
                }
                let tile = CellId::from_lat_lng(&LatLng::from_degrees(lat, lon))
                    .parent_at_level(Level::new(10))
                    .0;
                let mut aliases = vec![norm.clone()];
                if let Some(stripped) = strip_directional_affix(&norm) {
                    aliases.push(stripped);
                }
                for a in aliases {
                    street_by_tile
                        .entry((a.clone(), tile))
                        .or_default()
                        .push((eid, lat, lon));
                    street_by_name
                        .entry(a)
                        .or_default()
                        .push((eid, lat, lon));
                }
            }
        }
        drop(core);

        info!(
            streets_indexed = street_by_name.len(),
            parcels = parcels.len(),
            "linking parcels against core.db streets in parallel"
        );

        struct Prepared {
            apn_norm: String,
            apn_display: String,
            street_entity_id: Option<i64>,
            from_number: String,
            to_number: String,
            from_num_int: Option<i64>,
            to_num_int: Option<i64>,
            lat: f64,
            lon: f64,
            postcode: String,
            geom_wkb: Vec<u8>,
        }

        let prepared: Vec<Prepared> = parcels
            .par_iter()
            .map(|p| {
                let sid = p.street_norm.as_deref().and_then(|sn| {
                    let tile = CellId::from_lat_lng(&LatLng::from_degrees(p.lat, p.lon))
                        .parent_at_level(Level::new(10))
                        .0;
                    find_nearest_street(sn, tile, p.lat, p.lon, &street_by_tile, &street_by_name)
                        .or_else(|| {
                            strip_directional_affix(sn).and_then(|s| {
                                find_nearest_street(
                                    &s,
                                    tile,
                                    p.lat,
                                    p.lon,
                                    &street_by_tile,
                                    &street_by_name,
                                )
                            })
                        })
                });
                let from_s = p.from_number.clone().unwrap_or_default();
                let to_s = p.to_number.clone().unwrap_or_else(|| from_s.clone());
                let from_int = parse_leading_int(&from_s);
                let to_int = parse_leading_int(&to_s).or(from_int);
                let (lo_int, hi_int) = match (from_int, to_int) {
                    (Some(a), Some(b)) => (Some(a.min(b)), Some(a.max(b))),
                    other => other,
                };
                Prepared {
                    apn_norm: p.apn_norm.clone(),
                    apn_display: p.apn_display.clone(),
                    street_entity_id: sid,
                    from_number: from_s,
                    to_number: to_s,
                    from_num_int: lo_int,
                    to_num_int: hi_int,
                    lat: p.lat,
                    lon: p.lon,
                    postcode: p.postcode.clone(),
                    geom_wkb: encode_wkb(&p.geometry),
                }
            })
            .collect();

        let parcels_linked = prepared
            .iter()
            .filter(|p| p.street_entity_id.is_some())
            .count();

        let mut conn = Connection::open(out_parcels_path)
            .with_context(|| format!("creating parcels.db {}", out_parcels_path.display()))?;
        apply_build_pragmas(&conn)?;
        create_parcels_only_tables(&conn)?;

        {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare(
                    "INSERT INTO parcels (parcel_id, apn_norm, apn_display, street_entity_id, from_number, to_number, from_num_int, to_num_int, lat, lon, postcode, geom_wkb)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?;
                for (idx, p) in prepared.iter().enumerate() {
                    let pid = (idx + 1) as i64;
                    stmt.execute(params![
                        pid,
                        &p.apn_norm,
                        &p.apn_display,
                        p.street_entity_id,
                        &p.from_number,
                        &p.to_number,
                        p.from_num_int,
                        p.to_num_int,
                        p.lat,
                        p.lon,
                        &p.postcode,
                        &p.geom_wkb,
                    ])?;
                }
            }
            {
                let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
                stmt.execute(params!["schema_version", SCHEMA_VERSION])?;
                stmt.execute(params!["parcels", prepared.len().to_string()])?;
                stmt.execute(params!["parcels_linked", parcels_linked.to_string()])?;
            }
            tx.commit()?;
        }

        finalize_parcels_build(&conn)?;
        drop(conn);

        let db_size_bytes = std::fs::metadata(out_parcels_path)?.len();
        let report = ParcelBuildReport {
            parcels: prepared.len(),
            parcels_linked,
            db_size_bytes,
            elapsed_secs: t0.elapsed().as_secs_f64(),
        };
        info!(?report, "standalone parcels.db build complete");
        Ok(report)
    }

    /// Build a vertically partitioned S2-clustered `buildings.db` sidecar (one per shard, e.g.
    /// `shards/ca/buildings.db`) for sub-millisecond Tier-2.5 building-snapped rooftop precision.
    pub fn build_buildings_db(
        out_buildings_path: &Path,
        buildings: &[RawBuilding],
    ) -> Result<BuildingBuildReport> {
        let t0 = Instant::now();
        if out_buildings_path.exists() {
            std::fs::remove_file(out_buildings_path).with_context(|| {
                format!("removing existing {}", out_buildings_path.display())
            })?;
        }
        if let Some(parent) = out_buildings_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        // Compute S2 Level-16 cells (~140m x 140m) in parallel and cluster rows along the S2
        // Hilbert curve so 1-4 cell neighborhood seeks touch contiguous SQLite pages.
        let mut rows: Vec<(i64, f64, f64, f32)> = buildings
            .par_iter()
            .map(|b| {
                let cid = CellId::from_lat_lng(&LatLng::from_degrees(b.lat, b.lon))
                    .parent_at_level(Level::new(16))
                    .0;
                (cell_to_sqlite_i64(cid), b.lat, b.lon, b.area_m2)
            })
            .collect();
        rows.par_sort_unstable_by_key(|r| r.0);

        let mut conn = Connection::open(out_buildings_path)
            .with_context(|| format!("creating {}", out_buildings_path.display()))?;
        apply_build_pragmas(&conn)?;
        create_buildings_only_tables(&conn)?;

        {
            let tx = conn.transaction()?;
            {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO buildings (s2_cell_16, lat, lon, area_m2) VALUES (?1, ?2, ?3, ?4)",
                )?;
                for &(cell, lat, lon, area) in &rows {
                    stmt.execute(params![cell, lat, lon, area as f64])?;
                }
            }
            {
                let mut stmt = tx.prepare("INSERT INTO meta (key, val) VALUES (?1, ?2)")?;
                stmt.execute(params!["schema_version", SCHEMA_VERSION])?;
                stmt.execute(params!["buildings", rows.len().to_string()])?;
            }
            tx.commit()?;
        }

        finalize_buildings_build(&conn)?;
        drop(conn);

        let db_size_bytes = std::fs::metadata(out_buildings_path)?.len();
        let report = BuildingBuildReport {
            buildings: rows.len(),
            db_size_bytes,
            elapsed_secs: t0.elapsed().as_secs_f64(),
        };
        info!(?report, "standalone buildings.db build complete");
        Ok(report)
    }
}

type StreetTileIndex = HashMap<(String, u64), Vec<(i64, f64, f64)>>;
type StreetNameIndex = HashMap<String, Vec<(i64, f64, f64)>>;

fn find_nearest_street(
    street_norm: &str,
    tile: u64,
    lat: f64,
    lon: f64,
    by_tile: &StreetTileIndex,
    by_name: &StreetNameIndex,
) -> Option<i64> {
    if let Some(cands) = by_tile.get(&(street_norm.to_string(), tile)) {
        let mut best: Option<(i64, f64)> = None;
        for &(eid, slat, slon) in cands {
            let d = haversine_meters(lat, lon, slat, slon);
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some((eid, d));
            }
        }
        if let Some((eid, d)) = best {
            if d <= 8_000.0 {
                return Some(eid);
            }
        }
    }
    if let Some(cands) = by_name.get(street_norm) {
        let mut best: Option<(i64, f64)> = None;
        for &(eid, slat, slon) in cands {
            let d = haversine_meters(lat, lon, slat, slon);
            if d <= 2_500.0 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((eid, d));
            }
        }
        return best.map(|(eid, _)| eid);
    }
    None
}

pub(crate) fn parse_leading_int(s: &str) -> Option<i64> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<i64>().ok()
    }
}

pub(crate) fn encode_i64_vec(vals: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vals.len() * 8);
    for &v in vals {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

pub(crate) fn decode_i64_vec(bytes: &[u8]) -> Vec<i64> {
    bytes
        .chunks_exact(8)
        .map(|c| i64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}
