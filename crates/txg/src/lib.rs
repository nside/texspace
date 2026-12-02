//! `texspace-txg` — Cloud-native HTTP-Range geocoding archive format (TXG v1).
//!
//! Pure Rust (`wasm32-unknown-unknown` & native, zero C/SQLite dependencies).
//! See `TXG_SPEC.md` for the full binary specification.

pub mod codec;
pub mod format;
pub mod layer;
pub mod overlay;
pub mod query;
pub mod tz;
pub mod writer;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};

pub use codec::{BlockRef, Compression, HEADER_SIZE, MAGIC_ROUTER, MAGIC_SHARD, hn_sort_key, s2_cell_l30};
pub use format::{
    AttrShardRow, RouterAdminRow, RouterHeader, RouterRoot, ShardCatalogEntry, ShardHeader,
    ShardRoot,
};
pub use query::{
    RangeReq, RangeStats, Step, TxgCache, TxgComponents, TxgHit, TxgNearbyHit, TxgNearbyRequest,
    TxgNearbyResponse, TxgPrefetchResponse, TxgQueryOptions, TxgReverseHit, TxgReverseResponse,
    TxgSearchResponse, TxgStructuredHit, TxgStructuredQuery, TxgStructuredResponse, TxgTarget,
    TxgVerifyResponse, run_sync, step_autocomplete, step_nearby, step_prefetch, step_reverse,
    step_search, step_structured, step_verify,
};
pub use overlay::{
    MAGIC_OVERLAY, OverlaySiteInput, OverlayWriteStats, pack_sites_to_overlay_txg,
    parse_overlay_geojson, write_overlay_txg,
};
pub use tz::{
    MAGIC_TZ, TxgTimezoneResponse, TzPolyInput, TzWriteStats, TzZoneInput, step_timezone,
    write_tz_txg,
};
pub use layer::{
    LayerFeatureInput, LayerWriteStats, MAGIC_LAYER, TxgEnrichResponse, TxgEnrichSpec,
    TxgLayerMatch, TxgLayerResponse, pack_geojson_to_layer_txg, step_enrich, step_layer_lookup,
    write_layer_txg,
};
pub use writer::{
    RouterWriteStats, ShardInputAddr, ShardInputAttr, ShardInputEntity, ShardWriteStats,
    write_router_txg, write_shard_txg,
};

/// Synchronous batch byte-range transport (local disk, in-memory, or native HTTP `Range:`).
pub trait RangeSource {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>>;
}

/// Local filesystem `RangeSource` rooted at a directory (or single `.txg` file).
pub struct FileRangeSource {
    base_dir: PathBuf,
}

impl FileRangeSource {
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        Self {
            base_dir: base_dir.as_ref().to_path_buf(),
        }
    }
}

impl RangeSource for FileRangeSource {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(reqs.len());
        for req in reqs {
            let req_path = Path::new(&req.path);
            let full = if req_path.is_absolute() {
                req_path.to_path_buf()
            } else if self.base_dir.is_file() {
                self.base_dir.clone()
            } else {
                self.base_dir.join(req_path)
            };
            let mut f = File::open(&full)
                .map_err(|e| anyhow!("failed to open TXG archive {}: {e}", full.display()))?;
            let file_len = f.metadata()?.len();
            if req.offset >= file_len {
                bail!(
                    "range offset {} beyond EOF {} in {}",
                    req.offset,
                    file_len,
                    full.display()
                );
            }
            let avail = (file_len - req.offset) as usize;
            let to_read = if req.clamp_eof {
                avail.min(req.len as usize)
            } else {
                if avail < req.len as usize {
                    bail!(
                        "range {}..{} exceeds EOF {} in {}",
                        req.offset,
                        req.offset + req.len as u64,
                        file_len,
                        full.display()
                    );
                }
                req.len as usize
            };
            f.seek(SeekFrom::Start(req.offset))?;
            let mut buf = vec![0u8; to_read];
            f.read_exact(&mut buf)?;
            out.push(buf);
        }
        Ok(out)
    }
}

/// In-memory `RangeSource` for unit tests and embedded buffers.
#[derive(Default)]
pub struct MemoryRangeSource {
    files: HashMap<String, Vec<u8>>,
}

impl MemoryRangeSource {
    pub fn insert(&mut self, path: impl Into<String>, bytes: Vec<u8>) {
        self.files.insert(path.into(), bytes);
    }
}

impl RangeSource for MemoryRangeSource {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::with_capacity(reqs.len());
        for req in reqs {
            let Some(data) = self.files.get(&req.path) else {
                bail!("missing in-memory TXG file: {}", req.path);
            };
            let start = req.offset as usize;
            if start >= data.len() {
                bail!("offset {start} beyond EOF {}", data.len());
            }
            let end = if req.clamp_eof {
                (start + req.len as usize).min(data.len())
            } else {
                let e = start + req.len as usize;
                if e > data.len() {
                    bail!("range {start}..{e} exceeds EOF {}", data.len());
                }
                e
            };
            out.push(data[start..end].to_vec());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Geometry, LineString, Point, Polygon, coord};
    use texspace_spatial::cover_point;
    use texspace_text::normalize_attribute;

    fn rect_poly(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Geometry<f64> {
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                coord! { x: min_lon, y: min_lat },
                coord! { x: max_lon, y: min_lat },
                coord! { x: max_lon, y: max_lat },
                coord! { x: min_lon, y: max_lat },
                coord! { x: min_lon, y: min_lat },
            ]),
            vec![],
        ))
    }

    #[test]
    fn txg_roundtrip_routed_search_verify_autocomplete_reverse_and_border_fix() {
        let dir = std::env::temp_dir().join(format!("texspace_txg_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shards")).unwrap();

        let sf_lat = 37.72047;
        let sf_lon = -122.43765;
        let mission_fp = cover_point(sf_lat, sf_lon, 500.0, 4);
        let sf_fp = cover_point(37.76, -122.44, 10_000.0, 8);
        let zip_fp = cover_point(sf_lat, sf_lon, 2_000.0, 6);

        let entities = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_REGION,
                source: 5,
                popularity: 0.98,
                lat: 36.7,
                lon: -119.5,
                name: "California".into(),
                geometry: Some(rect_poly(-124.5, 32.5, -114.0, 42.0)),
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_COUNTY,
                source: 5,
                popularity: 0.78,
                lat: 37.76,
                lon: -122.44,
                name: "San Francisco".into(),
                geometry: Some(rect_poly(-122.52, 37.708, -122.36, 37.812)),
            },
            ShardInputEntity {
                orig_entity_id: 3,
                layer: query::LAYER_LOCALITY,
                source: 5,
                popularity: 0.87,
                lat: 37.788,
                lon: -122.408,
                name: "San Francisco".into(),
                geometry: Some(Geometry::Point(Point::new(-122.408, 37.788))),
            },
            ShardInputEntity {
                orig_entity_id: 4,
                layer: query::LAYER_LOCALITY,
                source: 5,
                popularity: 0.70,
                lat: 37.690,
                lon: -122.472,
                name: "Daly City".into(),
                geometry: Some(rect_poly(-122.50, 37.650, -122.41, 37.707)),
            },
            ShardInputEntity {
                orig_entity_id: 5,
                layer: query::LAYER_POSTALCODE,
                source: 5,
                popularity: 0.60,
                lat: sf_lat,
                lon: sf_lon,
                name: "94112".into(),
                geometry: Some(rect_poly(-122.46, 37.710, -122.42, 37.735)),
            },
            ShardInputEntity {
                orig_entity_id: 10,
                layer: query::LAYER_STREET,
                source: 1,
                popularity: 0.65,
                lat: sf_lat,
                lon: sf_lon,
                name: "Mission Street".into(),
                geometry: Some(Geometry::LineString(LineString::from(vec![
                    coord! { x: -122.440, y: 37.715 },
                    coord! { x: -122.43765, y: 37.72047 },
                    coord! { x: -122.435, y: 37.726 },
                ]))),
            },
        ];

        let attrs = vec![
            ShardInputAttr {
                norm: normalize_attribute("Mission Street"),
                idf: 10.0,
                footprint: mission_fp.clone(),
                postings: mission_fp.cells().iter().map(|&c| (c, 10)).collect(),
            },
            ShardInputAttr {
                norm: normalize_attribute("San Francisco"),
                idf: 11.0,
                footprint: sf_fp.clone(),
                postings: sf_fp.cells().iter().map(|&c| (c, 3)).collect(),
            },
            ShardInputAttr {
                norm: "94112".to_string(),
                idf: 13.0,
                footprint: zip_fp.clone(),
                postings: zip_fp.cells().iter().map(|&c| (c, 5)).collect(),
            },
        ];

        let addrs = vec![
            ShardInputAddr {
                orig_street_id: 10,
                housenumber: "4865".into(),
                lat: sf_lat,
                lon: sf_lon,
                postcode: "94112".into(),
                is_parcel: true,
                apn: "6272-015B".into(),
            },
            ShardInputAddr {
                orig_street_id: 10,
                housenumber: "4875".into(),
                lat: sf_lat + 0.0004,
                lon: sf_lon + 0.0002,
                postcode: "94112".into(),
                is_parcel: false,
                apn: String::new(),
            },
        ];

        let shard_stats = write_shard_txg(
            &dir.join("shards/us_ca.txg"),
            "us_ca",
            entities,
            attrs,
            addrs,
            Compression::Deflate,
        )
        .unwrap();

        let catalog = vec![ShardCatalogEntry {
            shard_id: "us_ca".into(),
            rel_path: "shards/us_ca.txg".into(),
            min_lat: 32.5,
            min_lon: -124.5,
            max_lat: 42.0,
            max_lon: -114.0,
            entity_count: shard_stats.entity_count,
            address_count: shard_stats.address_count,
            shard_root_end: shard_stats.root_end_offset,
        }];
        let router_attrs = vec![
            AttrShardRow {
                attr_norm: "mission st".into(),
                shard_mask: 1u128,
            },
            AttrShardRow {
                attr_norm: "san francisco".into(),
                shard_mask: 1u128,
            },
            AttrShardRow {
                attr_norm: "94112".into(),
                shard_mask: 1u128,
            },
        ];
        let router_admins = vec![RouterAdminRow {
            name_norm: "san francisco".into(),
            display_name: "San Francisco".into(),
            layer: query::LAYER_LOCALITY,
            pop_q8: 222,
            shard_idx: 0,
            lat: 37.788,
            lon: -122.408,
        }];
        write_router_txg(
            &dir.join("router.txg"),
            catalog,
            router_attrs,
            router_admins,
            Compression::Deflate,
        )
        .unwrap();

        let source = FileRangeSource::new(&dir);
        let target = TxgTarget::Routed {
            router_path: "router.txg".into(),
        };
        let mut cache = TxgCache::new();

        // 1. Verify exact parcel + unit extraction + consolidated city-county San Francisco (NOT Daly City!).
        let v = run_sync(&mut cache, &source, |c| {
            step_verify(
                &target,
                c,
                "4865 Mission St Apt 4B 94112 Oakland",
                &TxgQueryOptions::default(),
            )
        })
        .unwrap();
        assert!(v.verified);
        assert_eq!(v.status, "verified_parcel");
        assert_eq!(v.apn.as_deref(), Some("6272-015B"));
        assert_eq!(v.components.locality.as_deref(), Some("San Francisco"));
        assert_eq!(v.components.unit.as_deref(), Some("Apt 4B"));
        assert!(v.range_stats.rtt_rounds <= 6);

        // 2. Interpolated house number `4870 Mission St, San Francisco 94112` + warm cache!
        let s = run_sync(&mut cache, &source, |c| {
            step_search(
                &target,
                c,
                "4870 Mission St, San Francisco 94112",
                &TxgQueryOptions::default(),
            )
        })
        .unwrap();
        assert_eq!(s.results[0].match_level, "interpolated");
        assert_eq!(s.range_stats.rtt_rounds, 0); // 100% cache hit on warm query!

        // 3. Local Hilbert fuzzy rescue for typo `"4865 Mision St 94112"`!
        let fz = run_sync(&mut cache, &source, |c| {
            step_search(&target, c, "4865 Mision St 94112", &TxgQueryOptions::default())
        })
        .unwrap();
        assert!(!fz.results.is_empty());
        assert_eq!(fz.results[0].apn.as_deref(), Some("6272-015B"));

        // 4. Autocomplete with focus + highlights.
        let ac = run_sync(&mut cache, &source, |c| {
            step_autocomplete(
                &target,
                c,
                "4865 Miss",
                &TxgQueryOptions {
                    limit: 3,
                    focus_lat: Some(sf_lat),
                    focus_lon: Some(sf_lon),
                },
            )
        })
        .unwrap();
        assert_eq!(ac.results[0].label, "4865 Mission Street, San Francisco, 94112, California");
        assert!(!ac.results[0].highlights.is_empty());

        // 5. Reverse geocoding inside southern SF must return San Francisco, NOT Daly City!
        let rev = run_sync(&mut cache, &source, |c| {
            step_reverse(&target, c, sf_lat, sf_lon, 3)
        })
        .unwrap();
        assert_eq!(rev.results[0].apn.as_deref(), Some("6272-015B"));
        assert_eq!(rev.results[0].components.locality.as_deref(), Some("San Francisco"));

        // 6. Zero-CLI in-memory GeoJSON private overlay fusion into search, autocomplete, reverse & relational nearby!
        let gj = serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "id": "WH-42",
                    "properties": {
                        "name": "Acme Excelsior Warehouse",
                        "category": "warehouse",
                        "address": "4850 Mission St, San Francisco, CA",
                        "dock_doors": 12
                    },
                    "geometry": { "type": "Point", "coordinates": [-122.4371, 37.7209] }
                }
            ]
        })
        .to_string();
        assert_eq!(cache.mount_geojson("acme", &gj).unwrap(), 1);

        let ov_search = run_sync(&mut cache, &source, |c| {
            step_search(&target, c, "Acme Excelsior Warehouse", &TxgQueryOptions::default())
        })
        .unwrap();
        assert_eq!(ov_search.results[0].shard_id, "overlay:acme");
        assert_eq!(
            ov_search.results[0].properties.as_ref().unwrap()["dock_doors"].as_i64(),
            Some(12)
        );

        let near = run_sync(&mut cache, &source, |c| {
            step_nearby(
                &target,
                c,
                &TxgNearbyRequest {
                    query: Some("warehouses within 2km of 4865 Mission St, San Francisco 94112".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert_eq!(near.count, 1);
        assert_eq!(near.results[0].name, "Acme Excelsior Warehouse");
        assert_eq!(near.results[0].shard_id, "overlay:acme");
        assert!(near.results[0].distance_m < 100.0);

        // 7. Custom TXGL polygon layer + unified parallel `step_enrich`!
        let layer_path = dir.join("zones.txg");
        write_layer_txg(
            &layer_path,
            "delivery_zones",
            "SF test zones",
            &[LayerFeatureInput {
                id: "SF-SOUTH".into(),
                properties: serde_json::json!({ "zone": "SF-SOUTH", "sla_mins": 25 }),
                polygons: vec![Polygon::new(
                    LineString::from(vec![
                        coord! { x: -122.46, y: 37.70 },
                        coord! { x: -122.41, y: 37.70 },
                        coord! { x: -122.41, y: 37.74 },
                        coord! { x: -122.46, y: 37.74 },
                        coord! { x: -122.46, y: 37.70 },
                    ]),
                    vec![],
                )],
            }],
            None,
        )
        .unwrap();
        let enriched = run_sync(&mut cache, &source, |c| {
            step_enrich(
                &target,
                c,
                sf_lat,
                sf_lon,
                &TxgEnrichSpec {
                    reverse: true,
                    timezone: false,
                    spatial: true,
                    layers: vec!["zones.txg".into()],
                    ..Default::default()
                },
            )
        })
        .unwrap();
        assert_eq!(
            enriched.reverse.as_ref().unwrap().apn.as_deref(),
            Some("6272-015B")
        );
        assert!(enriched.spatial.is_some());
        assert_eq!(enriched.layers["delivery_zones"].len(), 1);
        assert_eq!(enriched.layers["delivery_zones"][0].id, "SF-SOUTH");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
