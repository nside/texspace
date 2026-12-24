//! Exercise pack-time containment and all three read paths on synthetic border shards.
use geo::{Geometry, LineString, Polygon};
use texspace_spatial::cover_point;
use texspace_text::normalize_attribute;
use texspace_txg::query::{LAYER_COUNTRY, LAYER_LOCALITY, LAYER_REGION, LAYER_STREET};
use texspace_txg::*;
fn entity(id: i64, layer: u8, name: &str, a: f64, b: f64) -> ShardInputEntity {
    let geometry = Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (-73.05, a),
            (-72.95, a),
            (-72.95, b),
            (-73.05, b),
            (-73.05, a),
        ]),
        vec![],
    ));
    ShardInputEntity {
        orig_entity_id: id,
        layer,
        source: 5,
        popularity: 0.90,
        lat: (a + b) / 2.,
        lon: -73.,
        name: name.into(),
        geometry: Some(geometry),
    }
}

fn street(id: i64, lat: f64) -> ShardInputEntity {
    ShardInputEntity {
        orig_entity_id: id,
        layer: LAYER_STREET,
        source: 1,
        popularity: 0.75,
        lat,
        lon: -73.0,
        name: "Juniper Street".into(),
        geometry: Some(Geometry::LineString(LineString::from(vec![
            (-73.001, lat),
            (-72.999, lat),
        ]))),
    }
}

fn addr(id: i64, lat: f64) -> ShardInputAddr {
    ShardInputAddr {
        orig_street_id: id,
        housenumber: "42".into(),
        lat,
        lon: -73.0,
        postcode: "10001".into(),
        is_parcel: false,
        is_range_anchor: false,
        apn: String::new(),
        to_hn: 0,
    }
}

fn build(
    shard_id: &str,
    entities: Vec<ShardInputEntity>,
    addrs: Vec<ShardInputAddr>,
) -> (TxgTarget, MemoryRangeSource) {
    let dir = std::env::temp_dir();
    let file = format!("audit_{}_{}.txg", shard_id, std::process::id());
    let fp = cover_point(45.0, -73.0, 50000.0, 8);
    let attrs = vec![ShardInputAttr {
        norm: normalize_attribute("Juniper Street"),
        idf: 10.0,
        footprint: fp.clone(),
        postings: fp
            .cells()
            .iter()
            .flat_map(|&c| addrs.iter().map(move |a| (c, a.orig_street_id)))
            .collect(),
    }];
    write_shard_txg(
        &dir.join(&file),
        shard_id,
        entities,
        attrs,
        addrs,
        Compression::Deflate,
    )
    .unwrap();
    let mut source = MemoryRangeSource::default();
    source.insert(&file, std::fs::read(dir.join(&file)).unwrap());
    std::fs::remove_file(dir.join(&file)).unwrap();
    (TxgTarget::SingleShard { shard_path: file }, source)
}

#[test]
fn exact_rooftop_and_nearby_probe_recover_the_same_country() {
    let (target, src) = build(
        "us_ny",
        vec![
            entity(1, LAYER_COUNTRY, "United States", 44.8, 44.98),
            entity(2, LAYER_REGION, "Northland", 44.99, 45.1),
            entity(3, LAYER_LOCALITY, "Lakeview", 44.99, 45.01),
            street(10, 45.),
        ],
        vec![addr(10, 45.)],
    );
    let mut cache = TxgCache::new();
    for lat in [45., 45.00005] {
        let res = run_sync(&mut cache, &src, |c| step_reverse(&target, c, lat, -73., 1)).unwrap();
        let hit = &res.results[0];
        assert_eq!(hit.match_level, "rooftop");
        assert_eq!(hit.components.country.as_deref(), Some("United States"));
        assert_eq!(hit.components.country_code.as_deref(), Some("US"));
    }
}

#[test]
fn same_locality_name_different_countries() {
    let (target, src) = build(
        "mixed",
        vec![
            entity(1, LAYER_COUNTRY, "United States", 44.8, 44.98),
            entity(2, LAYER_COUNTRY, "Canada", 45.02, 45.2),
            entity(3, LAYER_REGION, "Southland", 44.8, 44.98),
            entity(4, LAYER_LOCALITY, "Lakeview", 44.93, 44.97),
            entity(5, LAYER_LOCALITY, "Lakeview", 45.03, 45.07),
            street(10, 44.95),
            street(11, 45.05),
        ],
        vec![addr(10, 44.95), addr(11, 45.05)],
    );
    let mut cache = TxgCache::new();
    let opts = TxgQueryOptions {
        limit: 10,
        ..TxgQueryOptions::default()
    };
    let search = run_sync(&mut cache, &src, |c| {
        step_search(&target, c, "42 Juniper Street", &opts)
    })
    .unwrap();
    let autocomplete = run_sync(&mut cache, &src, |c| {
        step_autocomplete(&target, c, "42 Juniper", &opts)
    })
    .unwrap();
    for response in [search, autocomplete] {
        let north = response
            .results
            .iter()
            .find(|h| h.lat > 45.)
            .unwrap()
            .components
            .as_ref()
            .unwrap();
        assert_eq!(north.country_code.as_deref(), Some("CA"));
        assert_eq!(north.region, None);
        let south = response
            .results
            .iter()
            .find(|h| h.lat < 45.)
            .unwrap()
            .components
            .as_ref()
            .unwrap();
        assert_eq!(south.region.as_deref(), Some("Southland"));
    }
}

#[test]
fn packed_region_does_not_cross_a_country_boundary() {
    let (target, src) = build(
        "border",
        vec![
            entity(1, LAYER_COUNTRY, "United States", 44.8, 45.0),
            entity(2, LAYER_COUNTRY, "Canada", 45.0, 45.2),
            entity(3, LAYER_REGION, "Southland", 44.8, 45.0),
            entity(4, LAYER_LOCALITY, "Lakeview", 45.0001, 45.07),
            street(10, 45.002),
        ],
        vec![addr(10, 45.002)],
    );
    let mut cache = TxgCache::new();
    let r = run_sync(&mut cache, &src, |c| {
        step_reverse(&target, c, 45.002, -73., 1)
    })
    .unwrap();
    let c = &r.results[0].components;
    assert_eq!(c.country.as_deref(), Some("Canada"));
    assert_eq!(
        c.region, None,
        "The only region ends at 45.0 in the southern country"
    );
}
