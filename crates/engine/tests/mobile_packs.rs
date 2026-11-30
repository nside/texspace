use std::path::PathBuf;

use geo::{Coord, Geometry, LineString, Point, Polygon};
use texspace_engine::{QueryOptions, ReverseOptions, TexspaceEngine};
use texspace_index::shard::{build_router_db, ShardInput};
use texspace_index::{
    build_metro_pack, build_world_base_pack, BuildConfig, IndexBuilder, MetroPackConfig,
    MobileAddressMode, WorldBaseConfig,
};
use texspace_ingest::{Layer, RawAddress, RawEntity, Source};
use texspace_spatial::haversine_meters;
use texspace_text::normalize_attribute;

fn rect_poly(min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64) -> Geometry<f64> {
    Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (min_lon, min_lat),
            (max_lon, min_lat),
            (max_lon, max_lat),
            (min_lon, max_lat),
            (min_lon, min_lat),
        ]),
        vec![],
    ))
}

fn line_geom(pts: &[(f64, f64)]) -> Geometry<f64> {
    Geometry::LineString(LineString::new(
        pts.iter().map(|&(la, lo)| Coord { x: lo, y: la }).collect(),
    ))
}

fn build_synthetic_planet(root: &std::path::Path) -> PathBuf {
    let shards_dir = root.join("shards");
    std::fs::create_dir_all(shards_dir.join("us_ca")).unwrap();
    std::fs::create_dir_all(shards_dir.join("gb_lon")).unwrap();

    // Shard 1: SF + California + SFO airport
    let sf_core = shards_dir.join("us_ca/core.db");
    {
        let mission_pts: Vec<(f64, f64)> = (0..20)
            .map(|i| (37.7500 + (i as f64) * 0.0001, -122.4200))
            .collect();
        let entities = vec![
            RawEntity {
                source: Source::Wof,
                layer: Layer::Country,
                source_id: "wof:85633793".into(),
                name: "United States".into(),
                shortcode: "US".into(),
                lat: 39.8,
                lon: -98.5,
                popularity: 0.98,
                attributes: vec![normalize_attribute("United States"), "us".into(), "usa".into()],
                parents: vec![],
                geometry: rect_poly(24.0, -125.0, 49.0, -66.0),
                point_radius_m: Layer::Country.default_point_radius_m(),
            },
            RawEntity {
                source: Source::Wof,
                layer: Layer::Region,
                source_id: "wof:85688637".into(),
                name: "California".into(),
                shortcode: "CA".into(),
                lat: 37.2,
                lon: -119.5,
                popularity: 0.95,
                attributes: vec![normalize_attribute("California"), "ca".into()],
                parents: vec![85633793],
                geometry: rect_poly(32.5, -124.5, 42.0, -114.1),
                point_radius_m: Layer::Region.default_point_radius_m(),
            },
            RawEntity {
                source: Source::Wof,
                layer: Layer::Locality,
                source_id: "wof:85922583".into(),
                name: "San Francisco".into(),
                shortcode: String::new(),
                lat: 37.7749,
                lon: -122.4194,
                popularity: 0.90,
                attributes: vec![normalize_attribute("San Francisco"), "sf".into()],
                parents: vec![85688637, 85633793],
                geometry: rect_poly(37.70, -122.52, 37.82, -122.35),
                point_radius_m: Layer::Locality.default_point_radius_m(),
            },
            RawEntity {
                source: Source::Geonames,
                layer: Layer::Landmark,
                source_id: "gn:5391989".into(),
                name: "San Francisco International Airport".into(),
                shortcode: "SFO".into(),
                lat: 37.6213,
                lon: -122.3790,
                popularity: 0.96,
                attributes: vec![
                    normalize_attribute("San Francisco International Airport"),
                    "sfo".into(),
                ],
                parents: vec![85688637, 85633793],
                geometry: Geometry::Point(Point::new(-122.3790, 37.6213)),
                point_radius_m: 1500.0,
            },
            // Low-popularity shop (layer=11) that MUST be excluded from world_base
            RawEntity {
                source: Source::Overture,
                layer: Layer::Venue,
                source_id: "ov:cafe1".into(),
                name: "Corner Espresso Bar".into(),
                shortcode: String::new(),
                lat: 37.7600,
                lon: -122.4200,
                popularity: 0.40,
                attributes: vec![normalize_attribute("Corner Espresso Bar")],
                parents: vec![85922583],
                geometry: Geometry::Point(Point::new(-122.4200, 37.7600)),
                point_radius_m: 120.0,
            },
            RawEntity {
                source: Source::Osm,
                layer: Layer::Street,
                source_id: "way:mission".into(),
                name: "Mission St".into(),
                shortcode: String::new(),
                lat: 37.7510,
                lon: -122.4200,
                popularity: 0.55,
                attributes: vec![normalize_attribute("Mission St"), "mission".into()],
                parents: vec![85922583, 85688637, 85633793],
                geometry: line_geom(&mission_pts),
                point_radius_m: 150.0,
            },
        ];

        // 20 linear even addresses 100..=138 + alphanumeric 102B
        let mut addresses: Vec<RawAddress> = (0..20)
            .map(|i| RawAddress {
                housenumber: (100 + i * 2).to_string(),
                street_norm: normalize_attribute("Mission St"),
                street_display: "Mission St".into(),
                city: "San Francisco".into(),
                postcode: "94110".into(),
                lat: 37.7500 + (i as f64) * 0.0001,
                lon: -122.4200,
            })
            .collect();
        addresses.push(RawAddress {
            housenumber: "102b".into(),
            street_norm: normalize_attribute("Mission St"),
            street_display: "Mission St".into(),
            city: "San Francisco".into(),
            postcode: "94110".into(),
            lat: 37.75012,
            lon: -122.42002,
        });

        IndexBuilder::new(BuildConfig::default())
            .build(&sf_core, entities, addresses, Vec::new())
            .unwrap();
    }

    // Shard 2: London + UK + Heathrow + Tokyo city (for world_base reach)
    let ldn_core = shards_dir.join("gb_lon/core.db");
    {
        let entities = vec![
            RawEntity {
                source: Source::Wof,
                layer: Layer::Country,
                source_id: "wof:85633159".into(),
                name: "United Kingdom".into(),
                shortcode: "GB".into(),
                lat: 54.0,
                lon: -2.0,
                popularity: 0.97,
                attributes: vec![normalize_attribute("United Kingdom"), "uk".into(), "gb".into()],
                parents: vec![],
                geometry: rect_poly(49.8, -8.2, 60.9, 1.8),
                point_radius_m: Layer::Country.default_point_radius_m(),
            },
            RawEntity {
                source: Source::Wof,
                layer: Layer::Locality,
                source_id: "wof:101750367".into(),
                name: "London".into(),
                shortcode: String::new(),
                lat: 51.5074,
                lon: -0.1278,
                popularity: 0.94,
                attributes: vec![normalize_attribute("London")],
                parents: vec![85633159],
                geometry: rect_poly(51.28, -0.52, 51.70, 0.34),
                point_radius_m: Layer::Locality.default_point_radius_m(),
            },
            RawEntity {
                source: Source::Geonames,
                layer: Layer::Landmark,
                source_id: "gn:2647216".into(),
                name: "London Heathrow Airport".into(),
                shortcode: "LHR".into(),
                lat: 51.4700,
                lon: -0.4543,
                popularity: 0.96,
                attributes: vec![
                    normalize_attribute("London Heathrow Airport"),
                    "heathrow".into(),
                    "lhr".into(),
                ],
                parents: vec![101750367, 85633159],
                geometry: Geometry::Point(Point::new(-0.4543, 51.4700)),
                point_radius_m: 1500.0,
            },
            RawEntity {
                source: Source::Osm,
                layer: Layer::Street,
                source_id: "way:baker".into(),
                name: "Baker St".into(),
                shortcode: String::new(),
                lat: 51.5237,
                lon: -0.1585,
                popularity: 0.65,
                attributes: vec![normalize_attribute("Baker St"), "baker".into()],
                parents: vec![101750367, 85633159],
                geometry: line_geom(&[(51.5200, -0.1585), (51.5260, -0.1585)]),
                point_radius_m: 150.0,
            },
            RawEntity {
                source: Source::Wof,
                layer: Layer::Locality,
                source_id: "wof:tokyo".into(),
                name: "Tokyo".into(),
                shortcode: String::new(),
                lat: 35.6762,
                lon: 139.6503,
                popularity: 0.96,
                attributes: vec![normalize_attribute("Tokyo")],
                parents: vec![],
                geometry: Geometry::Point(Point::new(139.6503, 35.6762)),
                point_radius_m: 8000.0,
            },
        ];
        let addresses = vec![RawAddress {
            housenumber: "221b".into(),
            street_norm: normalize_attribute("Baker St"),
            street_display: "Baker St".into(),
            city: "London".into(),
            postcode: "NW1 6XE".into(),
            lat: 51.52377,
            lon: -0.15854,
        }];
        IndexBuilder::new(BuildConfig::default())
            .build(&ldn_core, entities, addresses, Vec::new())
            .unwrap();
    }

    build_router_db(
        &[
            ShardInput {
                name: "us_ca".into(),
                core_path: sf_core,
                parcels_path: None,
            },
            ShardInput {
                name: "gb_lon".into(),
                core_path: ldn_core,
                parcels_path: None,
            },
        ],
        &root.join("router.db"),
    )
    .unwrap();

    root.to_path_buf()
}

#[test]
fn mobile_packs_build_thin_and_query_multipack() {
    let uniq = format!(
        "texspace_mobile_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let tmp = std::env::temp_dir().join(uniq);
    let planet = build_synthetic_planet(&tmp.join("planet"));
    let packs_dir = tmp.join("packs");
    std::fs::create_dir_all(&packs_dir).unwrap();

    // 1. Build world_base.db
    let wb_path = packs_dir.join("world_base.db");
    let wb_rep = build_world_base_pack(&planet, &wb_path, &WorldBaseConfig::default()).unwrap();
    assert_eq!(wb_rep.addresses_kept, 0, "world_base strips house-number rows");
    assert_eq!(
        wb_rep.entities, 8,
        "world_base keeps 2 countries + 1 region + 3 cities + 2 airports, excluding shops & streets"
    );

    // 2. Build SF metro pack with compact rooftop thinning
    let sf_path = packs_dir.join("sf_bay.db");
    let sf_rep = build_metro_pack(
        &planet,
        &sf_path,
        &MetroPackConfig {
            pack_id: "sf_bay".into(),
            bbox: (37.65, -122.55, 37.85, -122.30),
            address_mode: MobileAddressMode::Compact,
            ..MetroPackConfig::default()
        },
    )
    .unwrap();
    assert_eq!(sf_rep.addresses_input, 21);
    assert!(
        sf_rep.addresses_kept < sf_rep.addresses_input,
        "compact mode should thin linear addresses: kept {} / {}",
        sf_rep.addresses_kept,
        sf_rep.addresses_input
    );

    // 3. Build London metro pack in full mode
    let ldn_path = packs_dir.join("london.db");
    let ldn_rep = build_metro_pack(
        &planet,
        &ldn_path,
        &MetroPackConfig {
            pack_id: "london".into(),
            bbox: (51.28, -0.52, 51.70, 0.34),
            address_mode: MobileAddressMode::Full,
            ..MetroPackConfig::default()
        },
    )
    .unwrap();
    assert_eq!(ldn_rep.addresses_kept, 1);

    // 4. Open via explicit `open_packs` AND via auto-discovered directory `open(&packs_dir)`
    let engine_explicit =
        TexspaceEngine::open_packs(&[wb_path.clone(), sf_path.clone(), ldn_path.clone()]).unwrap();
    let m_exp = engine_explicit.metadata();
    assert_eq!(m_exp.mode, "multi_pack");
    assert_eq!(m_exp.shards.len(), 3);

    let engine_auto = TexspaceEngine::open(&packs_dir).unwrap();
    let m_auto = engine_auto.metadata();
    assert_eq!(m_auto.mode, "multi_pack");
    assert_eq!(m_auto.shards.len(), 3);

    // 5. Verify thinned SF rooftop interpolation accuracy (house #110 was linearly thinned; true lat = 37.7505)
    let r_interp = engine_auto
        .query("110 Mission St, San Francisco", &QueryOptions::default())
        .unwrap();
    assert!(!r_interp.results.is_empty(), "110 Mission St should resolve");
    let err_m = haversine_meters(r_interp.results[0].lat, r_interp.results[0].lon, 37.7505, -122.4200);
    assert!(
        err_m < 15.0,
        "thinned rooftop interpolation error should be <15m, got {:.1}m",
        err_m
    );

    // 6. Verify preserved alphanumeric house number in SF (`102B`)
    let r_alpha = engine_auto
        .query("102B Mission St, San Francisco", &QueryOptions::default())
        .unwrap();
    assert!(!r_alpha.results.is_empty());
    assert_eq!(r_alpha.results[0].match_type, "address");
    assert!(haversine_meters(r_alpha.results[0].lat, r_alpha.results[0].lon, 37.75012, -122.42002) < 1.0);

    // 7. Verify London exact rooftop (`221B Baker St`)
    let r_ldn = engine_auto
        .query("221B Baker St, London", &QueryOptions::default())
        .unwrap();
    assert!(!r_ldn.results.is_empty());
    assert_eq!(r_ldn.results[0].match_type, "address");
    assert!(haversine_meters(r_ldn.results[0].lat, r_ldn.results[0].lon, 51.52377, -0.15854) < 5.0);

    // 8. Verify global fallback via world_base (`Tokyo` + `SFO`)
    let r_tokyo = engine_auto
        .query("Tokyo", &QueryOptions::default())
        .unwrap();
    assert!(!r_tokyo.results.is_empty());
    assert_eq!(r_tokyo.results[0].name, "Tokyo");

    let r_sfo = engine_auto
        .query("SFO", &QueryOptions::default())
        .unwrap();
    assert!(!r_sfo.results.is_empty());
    assert!(r_sfo.results[0].name.contains("San Francisco International"));

    // 9. Verify multi-pack reverse geocoding inside London
    let rev_ldn = engine_auto
        .reverse(51.52377, -0.15854, &ReverseOptions::default())
        .unwrap();
    assert!(!rev_ldn.results.is_empty());
    assert!(
        rev_ldn.results[0].label.contains("Baker") || rev_ldn.results[0].name.contains("Baker")
    );

    // Cleanup temp dir
    let _ = std::fs::remove_dir_all(&tmp);
}
