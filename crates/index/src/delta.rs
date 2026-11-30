//! Incremental LSM-style OSM delta overlay store (`osm_delta.db`).
//!
//! Keeps read-only planet/regional shards (`core.db`) 100% immutable and mmap-friendly while
//! applying minutely/hourly/daily OSM `.osc` / `.osc.gz` diffs atomically into a sibling
//! `osm_delta.db` (standard TEXSPACE query schema + persistent `delta_entities`, `delta_addresses`,
//! `delta_tombstones`, and `delta_meta` tables).
//!
//! Each diff batch rebuilds into `osm_delta.db.tmp` and commits via POSIX atomic `rename()`,
//! triggering zero-downtime live hot-reload in every running `TexspaceEngine` thread via file
//! fingerprint detection (`(len, mtime, inode)`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use geo::{Geometry, Point};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use texspace_ingest::{
    Layer, OsmDiffDelta, OsmReplicationState, RawAddress, RawEntity, Source,
};
use texspace_spatial::wkb::{decode_wkb, encode_wkb};
use texspace_text::{normalize_attribute, strip_directional_affix};

use crate::{BuildConfig, IndexBuilder};

/// Persistent metadata describing an `osm_delta.db` live replication overlay.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OsmDeltaMetadata {
    pub path: PathBuf,
    pub sequence: Option<u64>,
    pub timestamp: Option<String>,
    pub source_url: Option<String>,
    pub applied_diffs: u64,
    pub entities: i64,
    pub addresses: i64,
    pub tombstones: i64,
}

#[derive(Clone)]
struct StoredDeltaEntity {
    source_id: String,
    layer: Layer,
    name: String,
    lat: f64,
    lon: f64,
    popularity: f64,
    attributes: Vec<String>,
    geometry: Geometry<f64>,
}

#[derive(Clone)]
struct StoredDeltaAddress {
    source_id: String,
    addr: RawAddress,
}

pub struct OsmDeltaStore;

impl OsmDeltaStore {
    /// Inspect an existing `osm_delta.db` without loading its tables.
    pub fn read_metadata(path: &Path) -> Result<OsmDeltaMetadata> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening osm delta {}", path.display()))?;
        let mut meta = OsmDeltaMetadata {
            path: path.to_path_buf(),
            ..OsmDeltaMetadata::default()
        };
        if let Ok(mut stmt) = conn.prepare("SELECT key, val FROM delta_meta") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for row in rows.flatten() {
                    match row.0.as_str() {
                        "osm_sequence" => meta.sequence = row.1.parse::<u64>().ok(),
                        "osm_timestamp" if !row.1.is_empty() => meta.timestamp = Some(row.1),
                        "osm_source_url" if !row.1.is_empty() => meta.source_url = Some(row.1),
                        "applied_diffs" => meta.applied_diffs = row.1.parse::<u64>().unwrap_or(0),
                        "delta_entities" => meta.entities = row.1.parse::<i64>().unwrap_or(0),
                        "delta_addresses" => meta.addresses = row.1.parse::<i64>().unwrap_or(0),
                        "delta_tombstones" => meta.tombstones = row.1.parse::<i64>().unwrap_or(0),
                        _ => {}
                    }
                }
            }
        }
        Ok(meta)
    }

    /// Load all tombstoned `source_id`s from `osm_delta.db` so `TexspaceEngine` suppresses
    /// deleted OSM elements from immutable base shards.
    pub fn read_tombstones(path: &Path) -> Result<HashSet<String>> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening osm delta for tombstones {}", path.display()))?;
        let mut out = HashSet::new();
        let Ok(mut stmt) = conn.prepare("SELECT source_id FROM delta_tombstones") else {
            return Ok(out);
        };
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    /// Apply an `OsmDiffDelta` incrementally to `delta_db_path`, rebuilding a fresh TEXSPACE
    /// index into a temp file and swapping atomically via `rename()`.
    pub fn apply_delta(
        delta_db_path: &Path,
        delta: &OsmDiffDelta,
        checkpoint: Option<&OsmReplicationState>,
    ) -> Result<OsmDeltaMetadata> {
        if let Some(parent) = delta_db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let mut entities: HashMap<String, StoredDeltaEntity> = HashMap::new();
        let mut addresses: HashMap<String, StoredDeltaAddress> = HashMap::new();
        let mut tombstones: HashSet<String> = HashSet::new();
        let mut prev_applied: u64 = 0;
        let mut prev_seq: Option<u64> = None;
        let mut prev_ts: Option<String> = None;
        let mut prev_url: Option<String> = None;

        // 1. Load prior delta state if `osm_delta.db` already exists.
        if delta_db_path.exists() {
            let conn = Connection::open_with_flags(
                delta_db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            if let Ok(mut stmt) = conn.prepare("SELECT key, val FROM delta_meta") {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                {
                    for (k, v) in rows.flatten() {
                        match k.as_str() {
                            "applied_diffs" => prev_applied = v.parse().unwrap_or(0),
                            "osm_sequence" => prev_seq = v.parse().ok(),
                            "osm_timestamp" if !v.is_empty() => prev_ts = Some(v),
                            "osm_source_url" if !v.is_empty() => prev_url = Some(v),
                            _ => {}
                        }
                    }
                }
            }
            if let Ok(mut stmt) = conn.prepare(
                "SELECT source_id, layer, name, lat, lon, popularity, attrs_joined, geom_wkb
                 FROM delta_entities",
            ) {
                let rows = stmt.query_map([], |r| {
                    let source_id: String = r.get(0)?;
                    let layer_code: i64 = r.get(1)?;
                    let name: String = r.get(2)?;
                    let lat: f64 = r.get(3)?;
                    let lon: f64 = r.get(4)?;
                    let popularity: f64 = r.get(5)?;
                    let attrs_joined: String = r.get(6)?;
                    let wkb: Vec<u8> = r.get(7)?;
                    Ok((
                        source_id,
                        layer_code,
                        name,
                        lat,
                        lon,
                        popularity,
                        attrs_joined,
                        wkb,
                    ))
                })?;
                for row in rows {
                    let (source_id, layer_code, name, lat, lon, popularity, attrs_joined, wkb) =
                        row?;
                    let layer = Layer::from_u8(layer_code as u8);
                    let attributes: Vec<String> = attrs_joined
                        .split('\x1f')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    let geometry = decode_wkb(&wkb)
                        .unwrap_or_else(|_| Geometry::Point(Point::new(lon, lat)));
                    entities.insert(
                        source_id.clone(),
                        StoredDeltaEntity {
                            source_id,
                            layer,
                            name,
                            lat,
                            lon,
                            popularity,
                            attributes,
                            geometry,
                        },
                    );
                }
            }
            if let Ok(mut stmt) = conn.prepare(
                "SELECT source_id, street_norm, street_display, housenumber, city, postcode, lat, lon
                 FROM delta_addresses",
            ) {
                let rows = stmt.query_map([], |r| {
                    let source_id: String = r.get(0)?;
                    Ok(StoredDeltaAddress {
                        source_id,
                        addr: RawAddress {
                            street_norm: r.get(1)?,
                            street_display: r.get(2)?,
                            housenumber: r.get(3)?,
                            city: r.get(4)?,
                            postcode: r.get(5)?,
                            lat: r.get(6)?,
                            lon: r.get(7)?,
                        },
                    })
                })?;
                for row in rows {
                    let rec = row?;
                    addresses.insert(rec.source_id.clone(), rec);
                }
            }
            if let Ok(mut stmt) = conn.prepare("SELECT source_id FROM delta_tombstones") {
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                for row in rows {
                    tombstones.insert(row?);
                }
            }
        }

        // 2. Apply deletes first, then creates/modifies (handles delete+recreate cleanly).
        for sid in &delta.deletes {
            entities.remove(sid);
            addresses.remove(sid);
            tombstones.insert(sid.clone());
        }
        for ent in &delta.entities {
            tombstones.remove(&ent.source_id);
            entities.insert(
                ent.source_id.clone(),
                StoredDeltaEntity {
                    source_id: ent.source_id.clone(),
                    layer: ent.layer,
                    name: ent.name.clone(),
                    lat: ent.lat,
                    lon: ent.lon,
                    popularity: ent.popularity,
                    attributes: ent.attributes.clone(),
                    geometry: ent.geometry.clone(),
                },
            );
        }
        for (sid, addr) in &delta.addresses {
            tombstones.remove(sid);
            addresses.insert(
                sid.clone(),
                StoredDeltaAddress {
                    source_id: sid.clone(),
                    addr: addr.clone(),
                },
            );
        }

        // 3. Build searchable TEXSPACE entities & addresses.
        //    Synthesize lightweight Street / Locality / PostalCode containers for standalone
        //    address nodes so queries like `"777 Nova Market St, San Francisco 94103"` resolve
        //    with full token coverage inside `osm_delta.db` even when only the address node
        //    changed in the diff.
        let mut build_entities: Vec<RawEntity> = entities
            .values()
            .map(|e| RawEntity {
                source: Source::Osm,
                layer: e.layer,
                source_id: e.source_id.clone(),
                name: e.name.clone(),
                shortcode: String::new(),
                lat: e.lat,
                lon: e.lon,
                popularity: e.popularity,
                attributes: e.attributes.clone(),
                parents: Vec::new(),
                geometry: e.geometry.clone(),
                point_radius_m: e.layer.default_point_radius_m(),
            })
            .collect();

        // Track streets already present per ~5 km bucket so we only synthesize missing streets.
        let mut have_street: HashSet<(String, i32, i32)> = HashSet::new();
        for e in &build_entities {
            if e.layer == Layer::Street {
                for a in &e.attributes {
                    have_street.insert((a.clone(), (e.lat * 20.0) as i32, (e.lon * 20.0) as i32));
                }
            }
        }
        let mut synth_cities: HashMap<(String, i32, i32), (String, f64, f64)> = HashMap::new();
        let mut synth_postcodes: HashMap<(String, i32, i32), (String, f64, f64)> = HashMap::new();
        let mut build_addresses: Vec<RawAddress> = Vec::with_capacity(addresses.len());

        for rec in addresses.values() {
            let a = &rec.addr;
            build_addresses.push(a.clone());
            let b_lat = (a.lat * 20.0) as i32;
            let b_lon = (a.lon * 20.0) as i32;
            let key = (a.street_norm.clone(), b_lat, b_lon);
            if have_street.insert(key) {
                let mut attrs = vec![a.street_norm.clone()];
                if let Some(nodir) = strip_directional_affix(&a.street_norm) {
                    attrs.push(nodir);
                }
                attrs.sort();
                attrs.dedup();
                build_entities.push(RawEntity {
                    source: Source::Osm,
                    layer: Layer::Street,
                    source_id: format!("delta:street:{}:{b_lat}:{b_lon}", a.street_norm),
                    name: a.street_display.clone(),
                    shortcode: String::new(),
                    lat: a.lat,
                    lon: a.lon,
                    popularity: 0.48,
                    attributes: attrs,
                    parents: Vec::new(),
                    geometry: Geometry::Point(Point::new(a.lon, a.lat)),
                    point_radius_m: 150.0,
                });
            }
            if !a.city.is_empty() {
                let cn = normalize_attribute(&a.city);
                if cn.len() >= 2 {
                    synth_cities
                        .entry((cn, (a.lat * 5.0) as i32, (a.lon * 5.0) as i32))
                        .or_insert_with(|| (a.city.clone(), a.lat, a.lon));
                }
            }
            if !a.postcode.is_empty() {
                let pn = normalize_attribute(&a.postcode);
                if pn.len() >= 3 {
                    synth_postcodes
                        .entry((pn, (a.lat * 5.0) as i32, (a.lon * 5.0) as i32))
                        .or_insert_with(|| (a.postcode.clone(), a.lat, a.lon));
                }
            }
        }
        for ((cn, clat, clon), (disp, lat, lon)) in synth_cities {
            build_entities.push(RawEntity {
                source: Source::Osm,
                layer: Layer::Locality,
                source_id: format!("delta:city:{cn}:{clat}:{clon}"),
                name: disp,
                shortcode: String::new(),
                lat,
                lon,
                popularity: 0.50,
                attributes: vec![cn],
                parents: Vec::new(),
                geometry: Geometry::Point(Point::new(lon, lat)),
                point_radius_m: 8_000.0,
            });
        }
        for ((pn, plat, plon), (disp, lat, lon)) in synth_postcodes {
            build_entities.push(RawEntity {
                source: Source::Osm,
                layer: Layer::PostalCode,
                source_id: format!("delta:pc:{pn}:{plat}:{plon}"),
                name: disp,
                shortcode: String::new(),
                lat,
                lon,
                popularity: 0.45,
                attributes: vec![pn],
                parents: Vec::new(),
                geometry: Geometry::Point(Point::new(lon, lat)),
                point_radius_m: 6_000.0,
            });
        }

        // 4. Build fresh SQLite index to `.tmp` file, persist delta state tables, and atomic-rename!
        let tmp_path = delta_db_path.with_extension("db.tmp");
        let _ = std::fs::remove_file(&tmp_path);
        IndexBuilder::new(BuildConfig::default()).build(
            &tmp_path,
            build_entities,
            build_addresses,
            Vec::new(),
        )?;

        let new_applied = prev_applied + 1;
        let new_seq = checkpoint.map(|c| c.sequence).or(prev_seq);
        let new_ts = checkpoint
            .and_then(|c| (!c.timestamp.is_empty()).then(|| c.timestamp.clone()))
            .or(prev_ts);
        let new_url = checkpoint
            .and_then(|c| (!c.source_url.is_empty()).then(|| c.source_url.clone()))
            .or(prev_url);

        {
            let mut conn = Connection::open(&tmp_path)?;
            conn.execute_batch(
                "
                CREATE TABLE delta_meta (
                    key TEXT PRIMARY KEY,
                    val TEXT NOT NULL
                );
                CREATE TABLE delta_entities (
                    source_id    TEXT PRIMARY KEY,
                    layer        INTEGER NOT NULL,
                    name         TEXT NOT NULL,
                    lat          REAL NOT NULL,
                    lon          REAL NOT NULL,
                    popularity   REAL NOT NULL,
                    attrs_joined TEXT NOT NULL,
                    geom_wkb     BLOB NOT NULL
                );
                CREATE TABLE delta_addresses (
                    source_id      TEXT PRIMARY KEY,
                    street_norm    TEXT NOT NULL,
                    street_display TEXT NOT NULL,
                    housenumber    TEXT NOT NULL,
                    city           TEXT NOT NULL,
                    postcode       TEXT NOT NULL,
                    lat            REAL NOT NULL,
                    lon            REAL NOT NULL
                );
                CREATE TABLE delta_tombstones (
                    source_id TEXT PRIMARY KEY
                );
                ",
            )?;
            let tx = conn.transaction()?;
            {
                let mut ins_e = tx.prepare(
                    "INSERT INTO delta_entities
                     (source_id, layer, name, lat, lon, popularity, attrs_joined, geom_wkb)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                for e in entities.values() {
                    let attrs_joined = e.attributes.join("\x1f");
                    let wkb = encode_wkb(&e.geometry);
                    ins_e.execute(params![
                        e.source_id,
                        e.layer as i64,
                        e.name,
                        e.lat,
                        e.lon,
                        e.popularity,
                        attrs_joined,
                        wkb
                    ])?;
                }
                let mut ins_a = tx.prepare(
                    "INSERT INTO delta_addresses
                     (source_id, street_norm, street_display, housenumber, city, postcode, lat, lon)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                for a in addresses.values() {
                    ins_a.execute(params![
                        a.source_id,
                        a.addr.street_norm,
                        a.addr.street_display,
                        a.addr.housenumber,
                        a.addr.city,
                        a.addr.postcode,
                        a.addr.lat,
                        a.addr.lon
                    ])?;
                }
                let mut ins_t =
                    tx.prepare("INSERT INTO delta_tombstones (source_id) VALUES (?1)")?;
                for sid in &tombstones {
                    ins_t.execute(params![sid])?;
                }
                let mut ins_m =
                    tx.prepare("INSERT INTO delta_meta (key, val) VALUES (?1, ?2)")?;
                ins_m.execute(params!["applied_diffs", new_applied.to_string()])?;
                ins_m.execute(params!["delta_entities", entities.len().to_string()])?;
                ins_m.execute(params!["delta_addresses", addresses.len().to_string()])?;
                ins_m.execute(params!["delta_tombstones", tombstones.len().to_string()])?;
                if let Some(seq) = new_seq {
                    ins_m.execute(params!["osm_sequence", seq.to_string()])?;
                }
                if let Some(ts) = &new_ts {
                    ins_m.execute(params!["osm_timestamp", ts])?;
                }
                if let Some(url) = &new_url {
                    ins_m.execute(params!["osm_source_url", url])?;
                }
            }
            tx.commit()?;
        }

        std::fs::rename(&tmp_path, delta_db_path).with_context(|| {
            format!(
                "atomically replacing {} with {}",
                delta_db_path.display(),
                tmp_path.display()
            )
        })?;

        Ok(OsmDeltaMetadata {
            path: delta_db_path.to_path_buf(),
            sequence: new_seq,
            timestamp: new_ts,
            source_url: new_url,
            applied_diffs: new_applied,
            entities: entities.len() as i64,
            addresses: addresses.len() as i64,
            tombstones: tombstones.len() as i64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use texspace_ingest::parse_osc_reader;

    #[test]
    fn incremental_osm_delta_apply_modify_and_delete_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_osm_delta_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let delta_path = dir.join("osm_delta.db");

        let osc1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<osmChange version="0.6">
  <create>
    <node id="5001" lat="37.7750" lon="-122.4190">
      <tag k="addr:housenumber" v="777"/>
      <tag k="addr:street" v="Nova Market Street"/>
      <tag k="addr:city" v="San Francisco"/>
      <tag k="addr:postcode" v="94103"/>
    </node>
    <node id="5002" lat="37.7760" lon="-122.4180">
      <tag k="name" v="Orbit Espresso"/>
      <tag k="amenity" v="cafe"/>
    </node>
  </create>
</osmChange>"#;
        let d1 = parse_osc_reader(osc1.as_bytes(), None).unwrap();
        let cp1 = OsmReplicationState {
            sequence: 100,
            timestamp: "2026-11-30T06:00:00Z".into(),
            source_url: "https://planet.openstreetmap.org/replication/minute".into(),
        };
        let m1 = OsmDeltaStore::apply_delta(&delta_path, &d1, Some(&cp1)).unwrap();
        assert_eq!(m1.sequence, Some(100));
        assert_eq!(m1.applied_diffs, 1);
        assert_eq!(m1.entities, 1);
        assert_eq!(m1.addresses, 1);
        assert_eq!(m1.tombstones, 0);

        // Diff #2: rename node 5002 and delete node 5001 + external base node 9999
        let osc2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<osmChange version="0.6">
  <modify>
    <node id="5002" lat="37.7765" lon="-122.4185">
      <tag k="name" v="Orbit Coffee Lab"/>
      <tag k="amenity" v="cafe"/>
    </node>
  </modify>
  <delete>
    <node id="5001"/>
    <node id="9999"/>
  </delete>
</osmChange>"#;
        let d2 = parse_osc_reader(osc2.as_bytes(), None).unwrap();
        let cp2 = OsmReplicationState {
            sequence: 101,
            timestamp: "2026-11-30T06:01:00Z".into(),
            source_url: "https://planet.openstreetmap.org/replication/minute".into(),
        };
        let m2 = OsmDeltaStore::apply_delta(&delta_path, &d2, Some(&cp2)).unwrap();
        assert_eq!(m2.sequence, Some(101));
        assert_eq!(m2.applied_diffs, 2);
        assert_eq!(m2.entities, 1);
        assert_eq!(m2.addresses, 0);
        assert_eq!(m2.tombstones, 2);

        let tombs = OsmDeltaStore::read_tombstones(&delta_path).unwrap();
        assert!(tombs.contains("osm:node:5001"));
        assert!(tombs.contains("osm:node:9999"));
        assert!(!tombs.contains("osm:node:5002"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
