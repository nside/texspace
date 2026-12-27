//! `texspace-txg` — Cloud-native HTTP-Range geocoding archive format (TXG v4).
//!
//! Pure Rust (`wasm32-unknown-unknown` & native, zero C/SQLite dependencies).
//! See `TXG_SPEC.md` for the full binary specification.

pub mod codec;
pub mod country_code;
pub mod format;
mod hierarchy;
pub mod layer;
#[cfg(not(target_arch = "wasm32"))]
pub mod mmap;
pub mod overlay;
pub mod query;
pub mod tz;
pub mod v4;
pub mod writer;

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};

pub use codec::{
    BlockRef, Compression, HEADER_SIZE, MAGIC_ROUTER, MAGIC_SHARD, NO_ADDR_FENCE, NO_ADMIN,
    TXG_VERSION, hn_sort_key, s2_cell_l30,
};
pub use country_code::country_name_to_iso2;
#[cfg(not(target_arch = "wasm32"))]
pub use mmap::{MmapRangeSource, SharedBlockCache, TxgLocalEngine};
pub use v4::{
    AdminNameEntry, MacroPolyFence, POI_CAT_AIRPORT, POI_CAT_ATTRACTION, POI_CAT_BANK,
    POI_CAT_CIVIC, POI_CAT_COFFEE, POI_CAT_GROCERY, POI_CAT_HOSPITAL, POI_CAT_HOTEL,
    POI_CAT_LIBRARY, POI_CAT_MUSEUM, POI_CAT_PARK, POI_CAT_PHARMACY, POI_CAT_RESTAURANT,
    POI_CAT_SCHOOL, POI_CAT_STADIUM, POI_CAT_TRANSIT, PoiFence, RgeoAddr, RgeoFence, RgeoStreet,
    RgeoTile, ShardSet, TrigramRow, classify_poi_categories, repack_router_codec,
    repack_shard_codec,
};
pub use format::{
    AttrShardRow, RouterAdminRow, RouterHeader, RouterRoot, ShardCatalogEntry, ShardHeader,
    ShardRoot,
};
pub use query::{
    RangeReq, RangeStats, SearchSession, Step, TxgCache, TxgComponents, TxgHit, TxgNearbyHit,
    TxgNearbyRequest, TxgNearbyResponse, TxgPrefetchResponse, TxgQueryOptions, TxgReverseHit,
    TxgReverseResponse, TxgSearchResponse, TxgStructuredHit, TxgStructuredQuery,
    TxgStructuredResponse, TxgTarget, TxgVerifyResponse, run_sync, search_sync,
    set_dump_rank_features, step_autocomplete, step_nearby, step_prefetch, step_reverse,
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
                is_range_anchor: false,
                apn: "6272-015B".into(),
                to_hn: 4869,
            },
            ShardInputAddr {
                orig_street_id: 10,
                housenumber: "4875".into(),
                lat: sf_lat + 0.0004,
                lon: sf_lon + 0.0002,
                postcode: "94112".into(),
                is_parcel: false,
                is_range_anchor: false,
                apn: String::new(),
                to_hn: 0,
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
                shard_set: ShardSet::from_mask(1u128),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "san francisco".into(),
                shard_mask: 1u128,
                shard_set: ShardSet::from_mask(1u128),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "94112".into(),
                shard_mask: 1u128,
                shard_set: ShardSet::from_mask(1u128),
                top_shards: Vec::new(),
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

        // 1b. Verify TXS4 ranged cadastral parcel (`4865..=4869` odd -> `4867` resolves as parcel!).
        let rng_hit = run_sync(&mut cache, &source, |c| {
            step_search(
                &target,
                c,
                "4867 Mission St, San Francisco 94112",
                &TxgQueryOptions::default(),
            )
        })
        .unwrap();
        assert_eq!(rng_hit.results[0].match_level, "parcel");
        assert_eq!(rng_hit.results[0].apn.as_deref(), Some("6272-015B"));

        // 2. Interpolated house number `4873 Mission St, San Francisco 94112` + warm cache!
        let s = run_sync(&mut cache, &source, |c| {
            step_search(
                &target,
                c,
                "4873 Mission St, San Francisco 94112",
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

    #[test]
    fn lz4_codec_round_trip() {
        let cases: Vec<Vec<u8>> = vec![
            Vec::new(),
            b"abc".to_vec(),
            b"4865 Mission St, San Francisco, CA 94112".repeat(120),
            (0..8192u32)
                .map(|i| ((i.wrapping_mul(2654435761) >> 24) & 0xFF) as u8)
                .collect(),
            {
                let mut v = Vec::new();
                for i in 0..500u32 {
                    v.extend_from_slice(format!("entity_{i:04}_san_francisco_mission_st\n").as_bytes());
                }
                v
            },
        ];
        for src in cases {
            let comp = crate::codec::compress_block(&src, Compression::Lz4).unwrap();
            let dec = crate::codec::decompress_block(&comp, Compression::Lz4, src.len()).unwrap();
            assert_eq!(dec, src);
        }
    }

    #[test]
    fn txg_v3_mmap_rgeo_multisegment_and_lz4_repack_round_trip() {
        use geo::{Geometry, LineString, MultiLineString, Polygon, coord};
        use texspace_spatial::cover_point;

        let dir = std::env::temp_dir().join(format!("texspace_txg_v3_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shards")).unwrap();

        let sf_lat = 37.72125;
        let sf_lon = -122.43755;
        let fp_sf = cover_point(sf_lat, sf_lon, 8_000.0, 6);
        let fp_mission = cover_point(sf_lat, sf_lon, 500.0, 4);

        let sf_poly = Polygon::new(
            LineString::from(vec![
                coord! { x: -122.52, y: 37.70 },
                coord! { x: -122.36, y: 37.70 },
                coord! { x: -122.36, y: 37.82 },
                coord! { x: -122.52, y: 37.82 },
                coord! { x: -122.52, y: 37.70 },
            ]),
            vec![],
        );
        // Multi-segment boulevard to verify TXS3 preserves ALL segments cleanly!
        let mission_mline = MultiLineString::new(vec![
            LineString::from(vec![
                coord! { x: -122.4385, y: 37.7200 },
                coord! { x: -122.4375, y: 37.7213 },
            ]),
            LineString::from(vec![
                coord! { x: -122.4250, y: 37.7520 },
                coord! { x: -122.4190, y: 37.7650 },
            ]),
        ]);

        let entities = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_COUNTRY,
                source: 1,
                popularity: 0.99,
                lat: 39.8,
                lon: -98.5,
                name: "United States".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_REGION,
                source: 1,
                popularity: 0.95,
                lat: 36.7,
                lon: -119.4,
                name: "California".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 3,
                layer: query::LAYER_LOCALITY,
                source: 1,
                popularity: 0.87,
                lat: 37.788,
                lon: -122.408,
                name: "San Francisco".into(),
                geometry: Some(Geometry::Polygon(sf_poly)),
            },
            ShardInputEntity {
                orig_entity_id: 4,
                layer: query::LAYER_POSTALCODE,
                source: 1,
                popularity: 0.55,
                lat: sf_lat,
                lon: sf_lon,
                name: "94112".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 5,
                layer: query::LAYER_STREET,
                source: 2,
                popularity: 0.65,
                lat: 37.765, // centroid far from 4865 Mission St to prove RGEO works!
                lon: -122.419,
                name: "Mission St".into(),
                geometry: Some(Geometry::MultiLineString(mission_mline)),
            },
        ];

        let cell_sf = fp_sf.cells()[0];
        let cell_m = fp_mission.cells()[0];
        // Generate > 70 postings for `"mission st"` so we ALSO exercise TXS3 `SpilledPages`!
        let mut mission_postings: Vec<(u64, i64)> = vec![(cell_m, 5)];
        for i in 0..80u64 {
            mission_postings.push((cell_m.wrapping_add(i.wrapping_mul(16)), 5));
        }
        let attrs = vec![
            ShardInputAttr {
                norm: "san francisco".into(),
                idf: 5.5,
                footprint: fp_sf.clone(),
                postings: vec![(cell_sf, 3)],
            },
            ShardInputAttr {
                norm: "94112".into(),
                idf: 9.0,
                footprint: fp_mission.clone(),
                postings: vec![(cell_m, 4)],
            },
            ShardInputAttr {
                norm: "mission st".into(),
                idf: 8.5,
                footprint: fp_mission.clone(),
                postings: mission_postings,
            },
        ];
        let addrs = vec![
            ShardInputAddr {
                orig_street_id: 5,
                housenumber: "4865".into(),
                lat: sf_lat,
                lon: sf_lon,
                postcode: "94112".into(),
                is_parcel: true,
                is_range_anchor: false,
                apn: "6272-015B".into(),
                to_hn: 0,
            },
            ShardInputAddr {
                orig_street_id: 5,
                housenumber: "4871".into(),
                lat: 37.72110,
                lon: -122.43765,
                postcode: "94112".into(),
                is_parcel: false,
                is_range_anchor: false,
                apn: String::new(),
                to_hn: 0,
            },
        ];

        let shard_path = dir.join("shards/us_ca.txg");
        let shard_stats = write_shard_txg(
            &shard_path,
            "us_ca",
            entities,
            attrs,
            addrs,
            Compression::Deflate,
        )
        .unwrap();
        assert!(shard_stats.post_blocks >= 1);
        assert!(shard_stats.macro_poly_blocks >= 1);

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
        let mut sset = ShardSet::from_mask(1u128);
        sset.insert(0);
        let router_attrs = vec![
            AttrShardRow {
                attr_norm: "mission st".into(),
                shard_mask: 1u128,
                shard_set: sset.clone(),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "san francisco".into(),
                shard_mask: 1u128,
                shard_set: sset.clone(),
                top_shards: vec![(0, 222)],
            },
            AttrShardRow {
                attr_norm: "94112".into(),
                shard_mask: 1u128,
                shard_set: sset,
                top_shards: Vec::new(),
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

        // Test via `TxgLocalEngine` (`MmapRangeSource` + 16-shard `SharedBlockCache`)!
        let engine = TxgLocalEngine::open(&dir).unwrap();
        let res = engine
            .search(
                "4865 Mission St, San Francisco 94112",
                &TxgQueryOptions::default(),
            )
            .unwrap();
        assert!(!res.results.is_empty());
        assert_eq!(res.results[0].match_level, "parcel");
        assert_eq!(res.results[0].apn.as_deref(), Some("6272-015B"));
        assert_eq!(
            res.results[0].components.as_ref().unwrap().locality.as_deref(),
            Some("San Francisco")
        );
        // Verify TXR3 + TXS3 cold query ran with <= 5 RTTs!
        assert!(
            res.range_stats.rtt_rounds <= 5,
            "expected <= 5 cold RTTs on TXG v3, got {}",
            res.range_stats.rtt_rounds
        );

        // Verify TXS3 1-RTT `RGEO` reverse resolves 4865 Mission St even though street centroid is 5km away!
        let rev = engine.reverse(sf_lat, sf_lon, 3).unwrap();
        assert!(!rev.results.is_empty());
        assert_eq!(rev.results[0].housenumber.as_deref(), Some("4865"));
        assert_eq!(rev.results[0].apn.as_deref(), Some("6272-015B"));
        assert!(
            rev.range_stats.rtt_rounds <= 2,
            "expected <= 2 warm RTTs for TXS3 RGEO reverse, got {}",
            rev.range_stats.rtt_rounds
        );

        // Lossless Deflate -> LZ4 repack round-trip!
        let dir_lz4 = dir.join("lz4_out");
        let (_, _, new_root_end) = repack_shard_codec(
            &shard_path,
            &dir_lz4.join("shards/us_ca.txg"),
            Compression::Lz4,
        )
        .unwrap();
        let mut root_ends = HashMap::new();
        root_ends.insert("shards/us_ca.txg".to_string(), new_root_end);
        repack_router_codec(
            &dir.join("router.txg"),
            &dir_lz4.join("router.txg"),
            Compression::Lz4,
            &root_ends,
        )
        .unwrap();

        let lz4_engine = TxgLocalEngine::open(&dir_lz4).unwrap();
        let res_lz4 = lz4_engine
            .search(
                "4865 Mission St, San Francisco 94112",
                &TxgQueryOptions::default(),
            )
            .unwrap();
        assert_eq!(res_lz4.results[0].match_level, "parcel");
        assert_eq!(res_lz4.results[0].apn.as_deref(), Some("6272-015B"));

        let rev_lz4 = lz4_engine.reverse(sf_lat, sf_lon, 3).unwrap();
        assert_eq!(rev_lz4.results[0].housenumber.as_deref(), Some("4865"));
        assert_eq!(rev_lz4.results[0].apn.as_deref(), Some("6272-015B"));

        // Verify `verify` emits `"interpolated"` status for interpolated addresses & honors confidence >= 0.60.
        let v_lz4 = lz4_engine
            .verify(
                "4865 Mission St Apt 2B, San Francisco 94112",
                &TxgQueryOptions::default(),
            )
            .unwrap();
        assert!(v_lz4.verified);
        assert!(v_lz4.deliverable);
        assert_eq!(v_lz4.status, "verified_parcel");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn txr3_boot_routing_guards_leading_housenumber_and_contradicting_country() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_txr3_route_guard_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shards")).unwrap();

        // Shard 0 = NY (has postal prefix 128xx and town "Manor")
        let ny_path = dir.join("shards/us_ny.txg");
        let fp_ny = cover_point(43.3, -73.6, 5_000.0, 4);
        let ny_ents = vec![ShardInputEntity {
            orig_entity_id: 1,
            layer: query::LAYER_LOCALITY,
            source: 1,
            popularity: 0.70,
            lat: 43.3,
            lon: -73.6,
            name: "Manor".into(),
            geometry: None,
        }];
        let ny_c = s2_cell_l30(43.3, -73.6);
        let ny_attrs = vec![
            ShardInputAttr {
                norm: "manor".into(),
                idf: 5.0,
                footprint: fp_ny.clone(),
                postings: vec![(ny_c, 1)],
            },
            ShardInputAttr {
                norm: "12836".into(),
                idf: 8.0,
                footprint: fp_ny,
                postings: vec![(ny_c, 1)],
            },
        ];
        let ny_st = write_shard_txg(&ny_path, "us_ny", ny_ents, ny_attrs, Vec::new(), Compression::Deflate).unwrap();

        // Shard 1 = TX (has postal prefix 786xx, "Manor", "TX", and house 12836)
        let tx_path = dir.join("shards/us_tx.txg");
        let fp_tx = cover_point(30.34, -97.55, 5_000.0, 4);
        let tx_c = s2_cell_l30(30.34, -97.55);
        let tx_ents = vec![
            ShardInputEntity {
                orig_entity_id: 10,
                layer: query::LAYER_LOCALITY,
                source: 1,
                popularity: 0.72,
                lat: 30.34,
                lon: -97.55,
                name: "Manor".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 11,
                layer: query::LAYER_STREET,
                source: 2,
                popularity: 0.5,
                lat: 30.341,
                lon: -97.551,
                name: "East US 290 Highway".into(),
                geometry: None,
            },
        ];
        let tx_attrs = vec![
            ShardInputAttr {
                norm: "manor".into(),
                idf: 5.0,
                footprint: fp_tx.clone(),
                postings: vec![(tx_c, 10)],
            },
            ShardInputAttr {
                norm: "tx".into(),
                idf: 3.0,
                footprint: fp_tx.clone(),
                postings: vec![(tx_c, 10)],
            },
            ShardInputAttr {
                norm: "78653".into(),
                idf: 8.5,
                footprint: fp_tx.clone(),
                postings: vec![(tx_c, 10), (tx_c, 11)],
            },
            ShardInputAttr {
                norm: "e us 290 hwy".into(),
                idf: 9.0,
                footprint: fp_tx,
                postings: vec![(tx_c, 11)],
            },
        ];
        let tx_addrs = vec![ShardInputAddr {
            orig_street_id: 11,
            housenumber: "12836".into(),
            lat: 30.3412,
            lon: -97.5512,
            postcode: "78653".into(),
            is_parcel: false,
            is_range_anchor: false,
            apn: String::new(),
            to_hn: 0,
        }];
        let tx_st = write_shard_txg(&tx_path, "us_tx", tx_ents, tx_attrs, tx_addrs, Compression::Deflate).unwrap();

        let catalog = vec![
            ShardCatalogEntry {
                shard_id: "us_ny".into(),
                rel_path: "shards/us_ny.txg".into(),
                min_lat: 40.0,
                min_lon: -79.0,
                max_lat: 45.0,
                max_lon: -71.0,
                entity_count: 1,
                address_count: 0,
                shard_root_end: ny_st.root_end_offset,
            },
            ShardCatalogEntry {
                shard_id: "us_tx".into(),
                rel_path: "shards/us_tx.txg".into(),
                min_lat: 25.0,
                min_lon: -106.0,
                max_lat: 37.0,
                max_lon: -93.0,
                entity_count: 2,
                address_count: 1,
                shard_root_end: tx_st.root_end_offset,
            },
        ];
        let mut s_both = ShardSet::empty();
        s_both.insert(0);
        s_both.insert(1);
        let router_attrs = vec![
            AttrShardRow {
                attr_norm: "12836".into(),
                shard_mask: 1,
                shard_set: ShardSet::from_u128(1),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "78653".into(),
                shard_mask: 2,
                shard_set: ShardSet::from_u128(2),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "manor".into(),
                shard_mask: 3,
                shard_set: s_both,
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "tx".into(),
                shard_mask: 2,
                shard_set: ShardSet::from_u128(2),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "e us 290 hwy".into(),
                shard_mask: 2,
                shard_set: ShardSet::from_u128(2),
                top_shards: Vec::new(),
            },
        ];
        let router_admins = vec![
            RouterAdminRow {
                name_norm: "manor".into(),
                display_name: "Manor".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 190,
                shard_idx: 0,
                lat: 43.3,
                lon: -73.6,
            },
            RouterAdminRow {
                name_norm: "manor".into(),
                display_name: "Manor".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 192,
                shard_idx: 1,
                lat: 30.34,
                lon: -97.55,
            },
            RouterAdminRow {
                name_norm: "tx".into(),
                display_name: "Texas".into(),
                layer: query::LAYER_REGION,
                pop_q8: 240,
                shard_idx: 1,
                lat: 31.0,
                lon: -99.0,
            },
        ];
        write_router_txg(
            &dir.join("router.txg"),
            catalog,
            router_attrs,
            router_admins,
            Compression::Deflate,
        )
        .unwrap();

        let eng = TxgLocalEngine::open(&dir).unwrap();
        let res = eng
            .search("12836 E US 290 Hwy, Manor, TX 78653", &TxgQueryOptions::default())
            .unwrap();
        assert!(!res.results.is_empty());
        assert_eq!(res.results[0].shard_id, "us_tx");
        assert_eq!(res.results[0].housenumber.as_deref(), Some("12836"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn txs3_rgeo_reverse_preserves_nearby_landmarks_over_distant_rooftops() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_txs3_rgeo_poi_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shard_path = dir.join("gb_lon.txg");

        // Landmark at (51.50550, -0.07540) and house ~147 m south at (51.50418, -0.07532).
        let lm_c = s2_cell_l30(51.50550, -0.07540);
        let st_c = s2_cell_l30(51.50418, -0.07532);
        let ents = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_LANDMARK,
                source: 2,
                popularity: 0.95,
                lat: 51.50550,
                lon: -0.07540,
                name: "Tower Bridge".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_STREET,
                source: 2,
                popularity: 0.5,
                lat: 51.50418,
                lon: -0.07532,
                name: "Shad Thames".into(),
                geometry: None,
            },
        ];
        let attrs = vec![
            ShardInputAttr {
                norm: "tower bridge".into(),
                idf: 10.0,
                footprint: cover_point(51.50550, -0.07540, 80.0, 4),
                postings: vec![(lm_c, 1)],
            },
            ShardInputAttr {
                norm: "shad thames".into(),
                idf: 9.0,
                footprint: cover_point(51.50418, -0.07532, 80.0, 4),
                postings: vec![(st_c, 2)],
            },
        ];
        let addrs = vec![ShardInputAddr {
            orig_street_id: 2,
            housenumber: "50".into(),
            lat: 51.50418,
            lon: -0.07532,
            postcode: "SE1 2LY".into(),
            is_parcel: false,
            is_range_anchor: false,
            apn: String::new(),
            to_hn: 0,
        }];
        write_shard_txg(&shard_path, "gb_lon", ents, attrs, addrs, Compression::Lz4).unwrap();

        let eng = TxgLocalEngine::open(&shard_path).unwrap();
        // Reverse right on Tower Bridge: must NOT short-circuit to 50 Shad Thames 147 m away!
        let rev_lm = eng.reverse(51.50550, -0.07540, 3).unwrap();
        assert!(!rev_lm.results.is_empty());
        assert_eq!(rev_lm.results[0].name, "Tower Bridge");
        assert_eq!(rev_lm.results[0].match_level, "poi");

        // Reverse right on 50 Shad Thames (<=25m): takes 1-RTT RGEO fast path!
        let rev_addr = eng.reverse(51.50418, -0.07532, 3).unwrap();
        assert!(!rev_addr.results.is_empty());
        assert_eq!(rev_addr.results[0].name, "50 Shad Thames");
        assert_eq!(rev_addr.results[0].match_level, "rooftop");

        // Also verify TXS3 `POIS` section roundtrips through LZ4 <-> Deflate repack AND powers nearby!
        let repacked = dir.join("gb_lon_deflate.txg");
        repack_shard_codec(&shard_path, &repacked, Compression::Deflate).unwrap();
        let eng2 = TxgLocalEngine::open(&repacked).unwrap();
        let nb = eng2
            .nearby(&TxgNearbyRequest {
                query: None,
                category: Some("tower".into()),
                lat: Some(51.5050),
                lon: Some(-0.0750),
                radius_m: 1_000.0,
                limit: 5,
                include_planet: true,
                include_overlays: false,
                direction: None,
                focus_lat: None,
                focus_lon: None,
            })
            .unwrap();
        assert_eq!(nb.results.len(), 1);
        assert_eq!(nb.results[0].name, "Tower Bridge");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn txg_v4_hot_places_trigram_lga_metro_macro_poly_and_poi_cats() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_txg_v4_features_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shards")).unwrap();

        // Shard 0 = UK London with Greater London region, point-only London metro, LGA wrapper
        // `City of Westminster`, street `Downing Street`, plus a Spanish park + fake `Park Hotel`.
        let gb_lat = 51.5034;
        let gb_lon = -0.1276;
        let lon_fp = cover_point(gb_lat, gb_lon, 15_000.0, 6);
        let st_fp = cover_point(gb_lat, gb_lon, 300.0, 4);
        let gb_ents = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_COUNTRY,
                source: 1,
                popularity: 0.99,
                lat: 54.0,
                lon: -2.0,
                name: "United Kingdom".into(),
                geometry: Some(rect_poly(-8.0, 49.5, 2.0, 59.0)),
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_REGION,
                source: 1,
                popularity: 0.92,
                lat: 51.50,
                lon: -0.12,
                name: "Greater London".into(),
                geometry: Some(rect_poly(-0.52, 51.28, 0.34, 51.70)),
            },
            ShardInputEntity {
                orig_entity_id: 3,
                layer: query::LAYER_LOCALITY,
                source: 1,
                popularity: 0.96,
                lat: 51.5074,
                lon: -0.1278,
                name: "London".into(),
                geometry: Some(Geometry::Point(Point::new(-0.1278, 51.5074))),
            },
            ShardInputEntity {
                orig_entity_id: 4,
                layer: query::LAYER_LOCALITY,
                source: 1,
                popularity: 0.72,
                lat: 51.500,
                lon: -0.130,
                name: "City of Westminster".into(),
                geometry: Some(rect_poly(-0.20, 51.48, -0.10, 51.54)),
            },
            ShardInputEntity {
                orig_entity_id: 5,
                layer: query::LAYER_STREET,
                source: 2,
                popularity: 0.68,
                lat: gb_lat,
                lon: gb_lon,
                name: "Downing Street".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 6,
                layer: query::LAYER_LANDMARK,
                source: 2,
                popularity: 0.85,
                lat: 51.5040,
                lon: -0.1320,
                name: "Parque de St James".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 7,
                layer: query::LAYER_VENUE,
                source: 5,
                popularity: 0.70,
                lat: 51.5036,
                lon: -0.1280,
                name: "Park Hotel Westminster".into(),
                geometry: None,
            },
        ];
        let gb_attrs = vec![
            ShardInputAttr {
                norm: "london".into(),
                idf: 8.0,
                footprint: lon_fp.clone(),
                postings: vec![(lon_fp.cells()[0], 3)],
            },
            ShardInputAttr {
                norm: "downing st".into(),
                idf: 11.0,
                footprint: st_fp.clone(),
                postings: vec![(st_fp.cells()[0], 5)],
            },
        ];
        let gb_addrs = vec![ShardInputAddr {
            orig_street_id: 5,
            housenumber: "10".into(),
            lat: gb_lat,
            lon: gb_lon,
            postcode: "SW1A 2AA".into(),
            is_parcel: false,
            is_range_anchor: false,
            apn: String::new(),
            to_hn: 0,
        }];
        let gb_st = write_shard_txg(
            &dir.join("shards/gb_lon.txg"),
            "gb_lon",
            gb_ents,
            gb_attrs,
            gb_addrs,
            Compression::Deflate,
        )
        .unwrap();

        // Build a router with 5,000 low-pop `"san a..."` villages BEFORE `"san francisco"` so
        // full `admin_fences` spans many blocks, proving `HOT_PLACES` resolves `"san "` in 1 RTT!
        let mut router_admins: Vec<RouterAdminRow> = Vec::with_capacity(5_010);
        for i in 0..5_000u32 {
            let nm = format!("san a{:04}", i);
            router_admins.push(RouterAdminRow {
                name_norm: nm.clone(),
                display_name: nm,
                layer: query::LAYER_LOCALITY,
                pop_q8: 80,
                shard_idx: 0,
                lat: 51.5,
                lon: -0.1,
            });
        }
        router_admins.push(RouterAdminRow {
            name_norm: "san francisco".into(),
            display_name: "San Francisco".into(),
            layer: query::LAYER_LOCALITY,
            pop_q8: 235,
            shard_idx: 0,
            lat: 37.7749,
            lon: -122.4194,
        });
        router_admins.push(RouterAdminRow {
            name_norm: "london".into(),
            display_name: "London".into(),
            layer: query::LAYER_LOCALITY,
            pop_q8: 245,
            shard_idx: 0,
            lat: 51.5074,
            lon: -0.1278,
        });

        let catalog = vec![ShardCatalogEntry {
            shard_id: "gb_lon".into(),
            rel_path: "shards/gb_lon.txg".into(),
            min_lat: 49.5,
            min_lon: -8.0,
            max_lat: 59.0,
            max_lon: 2.0,
            entity_count: gb_st.entity_count,
            address_count: gb_st.address_count,
            shard_root_end: gb_st.root_end_offset,
        }];
        let router_attrs = vec![
            AttrShardRow {
                attr_norm: "london".into(),
                shard_mask: 1,
                shard_set: ShardSet::from_mask(1),
                top_shards: vec![(0, 245)],
            },
            AttrShardRow {
                attr_norm: "downing st".into(),
                shard_mask: 1,
                shard_set: ShardSet::from_mask(1),
                top_shards: Vec::new(),
            },
        ];
        let r_stats = write_router_txg(
            &dir.join("router.txg"),
            catalog,
            router_attrs,
            router_admins,
            Compression::Deflate,
        )
        .unwrap();
        assert!(r_stats.hot_place_blocks >= 1);
        assert!(r_stats.trigram_blocks >= 1);

        let eng = TxgLocalEngine::open(&dir).unwrap();

        // 1. TXR4 `HOT_PLACES`: unfocused `"San "` finds `"San Francisco"` despite 5,000 `"san a..."` villages!
        let ac = eng
            .autocomplete("San ", &TxgQueryOptions { limit: 5, focus_lat: None, focus_lon: None })
            .unwrap();
        assert!(
            ac.results.iter().any(|h| h.name == "San Francisco"),
            "expected HOT_PLACES to surface San Francisco for 'San ', got {:?}",
            ac.results.iter().map(|h| &h.name).collect::<Vec<_>>()
        );

        // 2. TXR4 `ADMIN_TRIGRAM` + `MACRO_POLY`: char-0 typo `"Kondon"` routes globally & resolves `"London"`!
        let typo = eng.search("Kondon", &TxgQueryOptions::default()).unwrap();
        assert!(!typo.results.is_empty(), "expected trigram fallback to resolve 'Kondon'");
        assert_eq!(typo.results[0].name, "London");

        // 3. TXS4 5-slot `parent_admins` LGA/metro promotion: `10 Downing St` resolves `locality = "London"`,
        //    NOT `"City of Westminster"`!
        let rev = eng.reverse(gb_lat, gb_lon, 3).unwrap();
        assert_eq!(rev.results[0].components.locality.as_deref(), Some("London"));

        // 4. TXS4 native `POIS` `category_bits: u16`: `"parks"` finds `"Parque de St James"` and
        //    excludes `"Park Hotel Westminster"`!
        let nb = eng
            .nearby(&TxgNearbyRequest {
                category: Some("parks".into()),
                lat: Some(gb_lat),
                lon: Some(gb_lon),
                radius_m: 1_000.0,
                limit: 5,
                include_planet: true,
                include_overlays: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(nb.results.len(), 1);
        assert_eq!(nb.results[0].name, "Parque de St James");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clause_break_guard_blocks_cross_comma_street_affixes() {
        let q = "Астана, ул. Александра Пушкина, 23 Астана";
        let toks = texspace_text::tokenize(q);
        let mask = texspace_text::query_parse::compute_clause_break_mask(q, &toks);
        assert_ne!(mask, 0);
        // `"астана ул"` crosses comma after `"астана"` and ends with street-prefix `"ул"` -> blocked!
        assert!(texspace_text::query_parse::is_clause_breaking_street_span(&toks, 0, 2, mask));
        // `"ул александра пушкина"` stays inside its clause -> allowed!
        assert!(!texspace_text::query_parse::is_clause_breaking_street_span(&toks, 1, 3, mask));

        let q2 = "123 Main St, Austin";
        let toks2 = texspace_text::tokenize(q2);
        let mask2 = texspace_text::query_parse::compute_clause_break_mask(q2, &toks2);
        assert!(texspace_text::query_parse::is_clause_breaking_street_span(&toks2, 2, 2, mask2));
        assert!(!texspace_text::query_parse::is_clause_breaking_street_span(&toks2, 1, 2, mask2));
    }

    #[test]
    fn poi_tok_inverted_index_roundtrip_and_lookup() {
        let rows = vec![
            crate::v4::PoiTokRow {
                token: "guggenheim".into(),
                hids: vec![5, 42, 1024],
            },
            crate::v4::PoiTokRow {
                token: "museum".into(),
                hids: vec![1, 5, 99, 1024, 5000],
            },
        ];
        let raw = crate::v4::encode_poi_tok_block(&rows);
        let dec = crate::v4::decode_poi_tok_block(&raw).unwrap();
        assert_eq!(dec.len(), 2);
        assert_eq!(dec[0].token, "guggenheim");
        assert_eq!(dec[0].hids, vec![5, 42, 1024]);
        assert_eq!(dec[1].token, "museum");
        assert_eq!(dec[1].hids, vec![1, 5, 99, 1024, 5000]);

        let toks = crate::v4::extract_poi_index_tokens("Museo Nacional Centro de Arte");
        assert!(toks.contains(&"museo".to_string()));
        assert!(toks.contains(&"nacional".to_string()));
        assert!(toks.contains(&"centro".to_string()));
        assert!(toks.contains(&"arte".to_string()));
        assert!(!toks.contains(&"de".to_string()));

        // End-to-end shard write & `POI_TOK` lookup for a POI with NO verbatim `ATTR` entry.
        let dir = std::env::temp_dir().join(format!(
            "txg_poi_tok_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lat = 40.4080;
        let lon = -3.6945;
        let city_fp = texspace_spatial::cover_point(lat, lon, 12_000.0, 4);
        let entities = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: 3, // locality
                source: 1,
                popularity: 0.96,
                lat,
                lon,
                name: "Madrid".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: 10, // landmark — intentionally absent from `attrs`!
                source: 2,
                popularity: 0.72,
                lat: lat + 0.002,
                lon: lon + 0.002,
                name: "Museo Nacional Reina Sofia".into(),
                geometry: None,
            },
        ];
        let attrs = vec![ShardInputAttr {
            norm: "madrid".into(),
            idf: 2.0,
            footprint: city_fp.clone(),
            postings: vec![(city_fp.cells()[0], 1)],
        }];
        let shard_path = dir.join("test_es.txg");
        write_shard_txg(
            &shard_path,
            "test_es",
            entities,
            attrs,
            Vec::new(),
            Compression::Deflate,
        )
        .unwrap();

        let src = FileRangeSource::new(&dir);
        let mut cache = TxgCache::default();
        let target = TxgTarget::SingleShard {
            shard_path: "test_es.txg".into(),
        };
        let resp = search_sync(
            &mut cache,
            &src,
            &target,
            "Reina Sofia Museum, Madrid",
            &TxgQueryOptions::default(),
        )
        .unwrap();
        assert!(
            !resp.results.is_empty(),
            "expected POI_TOK to recall 'Museo Nacional Reina Sofia'"
        );
        assert_eq!(resp.results[0].name, "Museo Nacional Reina Sofia");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn metro_codes_iata_gate_and_monolithic_city_ranking() {
        let dir = std::env::temp_dir().join(format!(
            "txg_metro_code_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shards")).unwrap();

        // Shard 0: us_ny (New York locality, NYC storefront, "city" venue, 350 5th Ave)
        let ny_lat = 40.7484;
        let ny_lon = -73.9857;
        let ny_fp = texspace_spatial::cover_point(ny_lat, ny_lon, 15_000.0, 4);
        let us_ents = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_LOCALITY,
                source: 5,
                popularity: 0.943,
                lat: ny_lat,
                lon: ny_lon,
                name: "New York".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 5,
                layer: query::LAYER_REGION,
                source: 5,
                popularity: 0.961,
                lat: 42.9538,
                lon: -75.5268,
                name: "New York".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_VENUE,
                source: 2,
                popularity: 0.50,
                lat: ny_lat - 0.015,
                lon: ny_lon - 0.004,
                name: "Nyc".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 3,
                layer: query::LAYER_VENUE,
                source: 2,
                popularity: 0.544,
                lat: ny_lat - 0.04,
                lon: ny_lon + 0.01,
                name: "Urban Market".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 4,
                layer: query::LAYER_STREET,
                source: 1,
                popularity: 0.70,
                lat: ny_lat,
                lon: ny_lon,
                name: "5th Avenue".into(),
                geometry: None,
            },
        ];
        let us_attrs = vec![
            ShardInputAttr {
                norm: "new york".into(),
                idf: 5.0,
                footprint: ny_fp.clone(),
                postings: vec![(ny_fp.cells()[0], 1), (ny_fp.cells()[0], 5)],
            },
            ShardInputAttr {
                norm: "new york city".into(),
                idf: 7.5,
                footprint: ny_fp.clone(),
                postings: vec![(ny_fp.cells()[0], 1)],
            },
            ShardInputAttr {
                norm: "nyc".into(),
                idf: 13.5,
                footprint: ny_fp.clone(),
                postings: vec![(ny_fp.cells()[0], 2)],
            },
            ShardInputAttr {
                norm: "city".into(),
                idf: 8.5,
                footprint: ny_fp.clone(),
                postings: vec![(ny_fp.cells()[0], 3)],
            },
            ShardInputAttr {
                norm: "5th ave".into(),
                idf: 6.5,
                footprint: ny_fp.clone(),
                postings: vec![(ny_fp.cells()[0], 4)],
            },
        ];
        let us_addrs = vec![ShardInputAddr {
            orig_street_id: 4,
            housenumber: "350".into(),
            lat: ny_lat,
            lon: ny_lon,
            postcode: "10118".into(),
            apn: String::new(),
            is_parcel: false,
            is_range_anchor: false,
            to_hn: 0,
        }];
        let us_st = write_shard_txg(
            &dir.join("shards/us_ny.txg"),
            "us_ny",
            us_ents,
            us_attrs,
            us_addrs,
            Compression::Deflate,
        )
        .unwrap();

        // Shard 1: ae_gulf (United Arab Emirates country under "uae")
        let ae_lat = 24.4539;
        let ae_lon = 54.3773;
        let ae_fp = texspace_spatial::cover_point(ae_lat, ae_lon, 50_000.0, 4);
        let ae_ents = vec![ShardInputEntity {
            orig_entity_id: 1,
            layer: query::LAYER_COUNTRY,
            source: 5,
            popularity: 0.877,
            lat: ae_lat,
            lon: ae_lon,
            name: "United Arab Emirates".into(),
            geometry: None,
        }];
        let ae_attrs = vec![
            ShardInputAttr {
                norm: "uae".into(),
                idf: 7.0,
                footprint: ae_fp.clone(),
                postings: vec![(ae_fp.cells()[0], 1)],
            },
            ShardInputAttr {
                norm: "united arab emirates".into(),
                idf: 7.0,
                footprint: ae_fp.clone(),
                postings: vec![(ae_fp.cells()[0], 1)],
            },
        ];
        let ae_st = write_shard_txg(
            &dir.join("shards/ae_gulf.txg"),
            "ae_gulf",
            ae_ents,
            ae_attrs,
            Vec::new(),
            Compression::Deflate,
        )
        .unwrap();

        // Shard 2: sea_id_ph (non-canonical "UAE airport" campus)
        let id_lat = -6.12;
        let id_lon = 106.66;
        let id_fp = texspace_spatial::cover_point(id_lat, id_lon, 10_000.0, 4);
        let id_ents = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_CAMPUS,
                source: 5, // non-canonical (not SOURCE_CANONICAL=3)
                popularity: 0.557,
                lat: id_lat,
                lon: id_lon,
                name: "UAE airport".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_CAMPUS,
                source: 3, // SOURCE_CANONICAL, non-airport name "Mount Aue" under typo "uae airport"
                popularity: 0.719,
                lat: -5.8,
                lon: 144.6,
                name: "Mount Aue".into(),
                geometry: None,
            },
        ];
        let id_attrs = vec![ShardInputAttr {
            norm: "uae airport".into(),
            idf: 13.0,
            footprint: id_fp.clone(),
            postings: vec![(id_fp.cells()[0], 1), (id_fp.cells()[0], 2)],
        }];
        let id_st = write_shard_txg(
            &dir.join("shards/sea_id_ph.txg"),
            "sea_id_ph",
            id_ents,
            id_attrs,
            Vec::new(),
            Compression::Deflate,
        )
        .unwrap();

        // Shard 3: gb_lon (canonical Heathrow Airport + London NYC storefront)
        let gb_lat = 51.4700;
        let gb_lon = -0.4543;
        let gb_fp = texspace_spatial::cover_point(gb_lat, gb_lon, 15_000.0, 4);
        let gb_ents = vec![
            ShardInputEntity {
                orig_entity_id: 1,
                layer: query::LAYER_CAMPUS,
                source: 3, // SOURCE_CANONICAL
                popularity: 0.90,
                lat: gb_lat,
                lon: gb_lon,
                name: "London Heathrow Airport".into(),
                geometry: None,
            },
            ShardInputEntity {
                orig_entity_id: 2,
                layer: query::LAYER_VENUE,
                source: 2,
                popularity: 0.55,
                lat: 51.535,
                lon: -0.225,
                name: "NYC London".into(),
                geometry: None,
            },
        ];
        let gb_attrs = vec![
            ShardInputAttr {
                norm: "lhr airport".into(),
                idf: 11.0,
                footprint: gb_fp.clone(),
                postings: vec![(gb_fp.cells()[0], 1)],
            },
            ShardInputAttr {
                norm: "nyc london".into(),
                idf: 11.0,
                footprint: gb_fp.clone(),
                postings: vec![(gb_fp.cells()[0], 2)],
            },
        ];
        let gb_st = write_shard_txg(
            &dir.join("shards/gb_lon.txg"),
            "gb_lon",
            gb_ents,
            gb_attrs,
            Vec::new(),
            Compression::Deflate,
        )
        .unwrap();

        // Shard 4: asia_pk (competing high-pop city under "lhr")
        let pk_lat = 31.5204;
        let pk_lon = 74.3587;
        let pk_fp = texspace_spatial::cover_point(pk_lat, pk_lon, 20_000.0, 4);
        let pk_ents = vec![ShardInputEntity {
            orig_entity_id: 1,
            layer: query::LAYER_LOCALITY,
            source: 5,
            popularity: 0.90,
            lat: pk_lat,
            lon: pk_lon,
            name: "Lahore".into(),
            geometry: None,
        }];
        let pk_attrs = vec![ShardInputAttr {
            norm: "lhr".into(),
            idf: 8.5,
            footprint: pk_fp.clone(),
            postings: vec![(pk_fp.cells()[0], 1)],
        }];
        let pk_st = write_shard_txg(
            &dir.join("shards/asia_pk.txg"),
            "asia_pk",
            pk_ents,
            pk_attrs,
            Vec::new(),
            Compression::Deflate,
        )
        .unwrap();

        let catalog = vec![
            ShardCatalogEntry {
                shard_id: "us_ny".into(),
                rel_path: "shards/us_ny.txg".into(),
                min_lat: 40.0,
                min_lon: -75.0,
                max_lat: 42.0,
                max_lon: -72.0,
                entity_count: us_st.entity_count,
                address_count: us_st.address_count,
                shard_root_end: us_st.root_end_offset,
            },
            ShardCatalogEntry {
                shard_id: "ae_gulf".into(),
                rel_path: "shards/ae_gulf.txg".into(),
                min_lat: 22.0,
                min_lon: 51.0,
                max_lat: 26.5,
                max_lon: 56.5,
                entity_count: ae_st.entity_count,
                address_count: ae_st.address_count,
                shard_root_end: ae_st.root_end_offset,
            },
            ShardCatalogEntry {
                shard_id: "sea_id_ph".into(),
                rel_path: "shards/sea_id_ph.txg".into(),
                min_lat: -8.0,
                min_lon: 105.0,
                max_lat: -5.0,
                max_lon: 109.0,
                entity_count: id_st.entity_count,
                address_count: id_st.address_count,
                shard_root_end: id_st.root_end_offset,
            },
            ShardCatalogEntry {
                shard_id: "gb_lon".into(),
                rel_path: "shards/gb_lon.txg".into(),
                min_lat: 50.0,
                min_lon: -2.0,
                max_lat: 53.0,
                max_lon: 1.0,
                entity_count: gb_st.entity_count,
                address_count: gb_st.address_count,
                shard_root_end: gb_st.root_end_offset,
            },
            ShardCatalogEntry {
                shard_id: "asia_pk".into(),
                rel_path: "shards/asia_pk.txg".into(),
                min_lat: 30.0,
                min_lon: 72.0,
                max_lat: 33.0,
                max_lon: 76.0,
                entity_count: pk_st.entity_count,
                address_count: pk_st.address_count,
                shard_root_end: pk_st.root_end_offset,
            },
        ];
        let router_attrs = vec![
            AttrShardRow {
                attr_norm: "5th ave".into(),
                shard_mask: 1 << 0,
                shard_set: ShardSet::from_mask(1 << 0),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "city".into(),
                shard_mask: 1 << 0,
                shard_set: ShardSet::from_mask(1 << 0),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "lhr".into(),
                shard_mask: 1 << 4,
                shard_set: ShardSet::from_mask(1 << 4),
                top_shards: vec![(4, 230)],
            },
            AttrShardRow {
                attr_norm: "lhr airport".into(),
                shard_mask: 1 << 3,
                shard_set: ShardSet::from_mask(1 << 3),
                top_shards: vec![(3, 230)],
            },
            AttrShardRow {
                attr_norm: "new york".into(),
                shard_mask: 1 << 0,
                shard_set: ShardSet::from_mask(1 << 0),
                top_shards: vec![(0, 240)],
            },
            AttrShardRow {
                attr_norm: "new york city".into(),
                shard_mask: 1 << 0,
                shard_set: ShardSet::from_mask(1 << 0),
                top_shards: vec![(0, 240)],
            },
            AttrShardRow {
                attr_norm: "nyc".into(),
                shard_mask: 1 << 0,
                shard_set: ShardSet::from_mask(1 << 0),
                top_shards: Vec::new(),
            },
            AttrShardRow {
                attr_norm: "uae".into(),
                shard_mask: 1 << 1,
                shard_set: ShardSet::from_mask(1 << 1),
                top_shards: vec![(1, 223)],
            },
            AttrShardRow {
                attr_norm: "uae airport".into(),
                shard_mask: 1 << 2,
                shard_set: ShardSet::from_mask(1 << 2),
                top_shards: vec![(2, 183)],
            },
            AttrShardRow {
                attr_norm: "united arab emirates".into(),
                shard_mask: 1 << 1,
                shard_set: ShardSet::from_mask(1 << 1),
                top_shards: vec![(1, 223)],
            },
        ];
        let router_admins = vec![
            RouterAdminRow {
                name_norm: "new york".into(),
                display_name: "New York".into(),
                layer: query::LAYER_REGION,
                pop_q8: 245,
                shard_idx: 0,
                lat: 42.9538,
                lon: -75.5268,
            },
            RouterAdminRow {
                name_norm: "new york".into(),
                display_name: "New York".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 240,
                shard_idx: 0,
                lat: ny_lat,
                lon: ny_lon,
            },
            RouterAdminRow {
                name_norm: "new york city".into(),
                display_name: "New York".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 240,
                shard_idx: 0,
                lat: ny_lat,
                lon: ny_lon,
            },
            RouterAdminRow {
                name_norm: "uae".into(),
                display_name: "United Arab Emirates".into(),
                layer: query::LAYER_COUNTRY,
                pop_q8: 223,
                shard_idx: 1,
                lat: ae_lat,
                lon: ae_lon,
            },
            RouterAdminRow {
                name_norm: "lahore".into(),
                display_name: "Lahore".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 230,
                shard_idx: 4,
                lat: pk_lat,
                lon: pk_lon,
            },
            RouterAdminRow {
                name_norm: "lhr".into(),
                display_name: "Lahore".into(),
                layer: query::LAYER_LOCALITY,
                pop_q8: 230,
                shard_idx: 4,
                lat: pk_lat,
                lon: pk_lon,
            },
            RouterAdminRow {
                name_norm: "london heathrow airport".into(),
                display_name: "London Heathrow Airport".into(),
                layer: query::LAYER_CAMPUS,
                pop_q8: 230,
                shard_idx: 3,
                lat: gb_lat,
                lon: gb_lon,
            },
        ];
        write_router_txg(
            &dir.join("router.txg"),
            catalog,
            router_attrs,
            router_admins,
            Compression::Deflate,
        )
        .unwrap();

        let eng = TxgLocalEngine::open(&dir).unwrap();
        let lon_focus = TxgQueryOptions {
            limit: 5,
            focus_lat: Some(51.5074),
            focus_lon: Some(-0.1278),
        };

        // 1. "nyc" search (unfocused + London-focused) -> New York [locality]
        let s_nyc = eng.search("nyc", &TxgQueryOptions::default()).unwrap();
        assert_eq!(s_nyc.results[0].name, "New York");
        assert_eq!(s_nyc.results[0].layer, "locality");
        let s_nyc_foc = eng.search("nyc", &lon_focus).unwrap();
        assert_eq!(s_nyc_foc.results[0].name, "New York");
        assert_eq!(s_nyc_foc.results[0].layer, "locality");

        // 2. "nyc" autocomplete (unfocused + London-focused + single-shard) -> New York [locality]
        let ac_nyc = eng.autocomplete("nyc", &TxgQueryOptions::default()).unwrap();
        assert_eq!(ac_nyc.results[0].name, "New York");
        assert_eq!(ac_nyc.results[0].layer, "locality");
        let ac_nyc_foc = eng.autocomplete("nyc", &lon_focus).unwrap();
        assert_eq!(ac_nyc_foc.results[0].name, "New York");
        assert_eq!(ac_nyc_foc.results[0].layer, "locality");
        let src = FileRangeSource::new(&dir);
        let mut cache = TxgCache::default();
        let ac_single = run_sync(&mut cache, &src, |c| {
            step_autocomplete(
                &TxgTarget::SingleShard {
                    shard_path: "shards/us_ny.txg".into(),
                },
                c,
                "nyc",
                &TxgQueryOptions::default(),
            )
        })
        .unwrap();
        assert_eq!(ac_single.results[0].name, "New York");

        // 3. "New York City" -> monolithic New York [locality] beats piecewise "city" venue
        let s_nycity = eng.search("New York City", &TxgQueryOptions::default()).unwrap();
        assert_eq!(s_nycity.results[0].name, "New York");
        assert_eq!(s_nycity.results[0].layer, "locality");

        // 4. "350 5th Ave, NYC" autocomplete -> 350 5th Avenue [address]
        let ac_addr = eng
            .autocomplete("350 5th Ave, NYC", &TxgQueryOptions::default())
            .unwrap();
        assert!(!ac_addr.results.is_empty(), "expected autocomplete hits for '350 5th Ave, NYC'");
        assert!(ac_addr.results[0].name.contains("5th Avenue"));

        // 5. "uae" -> United Arab Emirates [country] beats non-canonical "UAE airport"
        let s_uae = eng.search("uae", &TxgQueryOptions::default()).unwrap();
        assert_eq!(s_uae.results[0].name, "United Arab Emirates");
        assert_eq!(s_uae.results[0].layer, "country");

        // 6. "lhr" -> canonical London Heathrow Airport [campus] beats Lahore city shard
        let s_lhr = eng.search("lhr", &TxgQueryOptions::default()).unwrap();
        assert_eq!(s_lhr.results[0].name, "London Heathrow Airport");
        assert_eq!(s_lhr.results[0].layer, "campus");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
