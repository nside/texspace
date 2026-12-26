//! Exercise packing, Range reads, scoring and verification on two neighboring localities.
use std::sync::atomic::{AtomicUsize, Ordering};

use geo::{Geometry, LineString, Polygon};
use texspace_spatial::cover_point;
use texspace_text::normalize_attribute;
use texspace_txg::query::{LAYER_LOCALITY, LAYER_STREET};
use texspace_txg::{
    Compression, MemoryRangeSource, ShardInputAddr, ShardInputAttr, ShardInputEntity, TxgCache,
    TxgQueryOptions, TxgTarget, TxgVerifyResponse, run_sync, step_autocomplete, step_search,
    step_verify, write_shard_txg,
};

fn rect(a: f64, b: f64) -> Geometry<f64> {
    Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (-73.05, a),
            (-72.95, a),
            (-72.95, b),
            (-73.05, b),
            (-73.05, a),
        ]),
        vec![],
    ))
}

fn addr(id: i64, number: &str, lat: f64) -> ShardInputAddr {
    ShardInputAddr {
        orig_street_id: id,
        housenumber: number.into(),
        lat,
        lon: -73.0,
        postcode: String::new(),
        is_parcel: false,
        is_range_anchor: false,
        apn: String::new(),
        to_hn: 0,
    }
}

const SOUTH: (i64, f64) = (10, 45.001);
const NORTH: (i64, f64) = (11, 45.019);
const BORDER: f64 = 45.01;

fn sample(
    streets: &[(i64, f64)],
    addrs: Vec<ShardInputAddr>,
    south_limit: f64,
) -> (TxgTarget, MemoryRangeSource) {
    let mut entities = vec![
        ShardInputEntity {
            orig_entity_id: 1,
            layer: LAYER_LOCALITY,
            source: 5,
            popularity: 0.90,
            lat: 45.0,
            lon: -73.0,
            name: "Brookville".into(),
            geometry: Some(rect(44.98, south_limit)),
        },
        ShardInputEntity {
            orig_entity_id: 2,
            layer: LAYER_LOCALITY,
            source: 5,
            popularity: 0.5,
            lat: 45.02,
            lon: -73.0,
            name: "Greenville".into(),
            geometry: Some(rect(BORDER.min(south_limit), 45.04)),
        },
    ];

    for &(id, lat) in streets {
        entities.push(ShardInputEntity {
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
        });
    }
    let fp = cover_point(45.0, -73.0, 5000.0, 6);
    let attrs = vec![
        ShardInputAttr {
            norm: normalize_attribute("Juniper Street"),
            idf: 10.0,
            footprint: fp.clone(),
            postings: fp
                .cells()
                .iter()
                .flat_map(|&c| streets.iter().map(move |&(id, _)| (c, id)))
                .collect(),
        },
        ShardInputAttr {
            norm: normalize_attribute("Brookville"),
            idf: 11.0,
            footprint: fp.clone(),
            postings: fp.cells().iter().map(|&c| (c, 1)).collect(),
        },
    ];

    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "texspace-address-{}-{}.txg",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed),
    ));
    write_shard_txg(
        &path,
        "sample",
        entities,
        attrs,
        addrs,
        Compression::Deflate,
    )
    .unwrap();
    let mut source = MemoryRangeSource::default();
    source.insert("sample.txg", std::fs::read(&path).unwrap());
    std::fs::remove_file(path).unwrap();
    let target = TxgTarget::SingleShard {
        shard_path: "sample.txg".into(),
    };
    (target, source)
}

fn verify(
    streets: &[(i64, f64)],
    addrs: Vec<ShardInputAddr>,
    south_limit: f64,
) -> TxgVerifyResponse {
    let (target, source) = sample(streets, addrs, south_limit);
    run_sync(&mut TxgCache::new(), &source, |cache| {
        step_verify(
            &target,
            cache,
            "999 Juniper Street, Brookville",
            &TxgQueryOptions::default(),
        )
    })
    .unwrap()
}

fn assert_street_only(hit: TxgVerifyResponse) {
    assert!(!hit.deliverable && !hit.verified);
    assert_eq!(hit.status, "street_only");
    assert_eq!(hit.precision, "street");
    assert!(hit.components.housenumber.is_none());
    assert_eq!(hit.label.as_deref(), Some("Juniper Street, Brookville"));
}

#[test]
fn autocomplete_does_not_invent_a_number_on_a_street() {
    let (target, source) = sample(&[SOUTH], vec![addr(SOUTH.0, "10", SOUTH.1)], BORDER);
    let hits = run_sync(&mut TxgCache::new(), &source, |cache| {
        step_autocomplete(&target, cache, "999 Juniper", &TxgQueryOptions::default())
    })
    .unwrap();
    let hit = hits.results.first().expect("street suggestion");
    assert_eq!(hit.match_level, "street");
    assert_eq!(hit.name, "Juniper Street");
    assert!(hit.housenumber.is_none());
    assert!(hit.components.as_ref().unwrap().housenumber.is_none());
}

#[test]
fn unnumbered_street_and_out_of_range_number_are_street_only() {
    assert_street_only(verify(&[SOUTH], vec![], BORDER));
    assert_street_only(verify(&[SOUTH], vec![addr(SOUTH.0, "10", SOUTH.1)], BORDER));
}

#[test]
fn replacing_a_neighboring_rooftop_with_a_local_street_snap_loses_address_precision() {
    assert_street_only(verify(
        &[SOUTH, NORTH],
        vec![addr(SOUTH.0, "10", SOUTH.1), addr(NORTH.0, "999", NORTH.1)],
        BORDER,
    ));
}

#[test]
fn a_rooftop_across_the_boundary_keeps_its_own_locality() {
    let hit = verify(&[NORTH], vec![addr(NORTH.0, "999", NORTH.1)], BORDER);
    assert_eq!(hit.status, "verified_rooftop");
    assert_eq!(hit.components.locality.as_deref(), Some("Greenville"));
    assert!(hit.components.neighbourhood.is_none());
}

#[test]
fn a_rooftop_override_across_the_boundary_takes_precedence_over_the_street_parent() {
    // A rooftop just north of a border, with the street centroid immediately south.
    let hit = verify(&[SOUTH], vec![addr(SOUTH.0, "999", 45.002)], 45.0015);
    assert_eq!(hit.status, "verified_rooftop");
    assert_eq!(hit.components.locality.as_deref(), Some("Greenville"));
}

#[test]
fn an_enclosing_metro_is_still_valid() {
    let hit = verify(&[NORTH], vec![addr(NORTH.0, "999", NORTH.1)], 45.05);
    assert_eq!(hit.status, "verified_rooftop");
    assert_eq!(hit.components.locality.as_deref(), Some("Brookville"));
}

#[test]
fn bracketing_rooftops_keep_interpolated_precision() {
    let hit = verify(
        &[SOUTH],
        vec![
            addr(SOUTH.0, "997", 45.0009),
            addr(SOUTH.0, "1001", 45.0011),
        ],
        BORDER,
    );
    assert_eq!(hit.precision, "interpolated");
    assert_eq!(hit.components.housenumber.as_deref(), Some("999"));
    assert!(hit.deliverable && hit.verified);
}

#[test]
fn bare_street_address_finds_exact_rooftop_past_cluster_cap_without_self_anchor_bias() {
    // 16 spatially separated (>10 km apart) towns share the same street name; only town #15
    // (well past the 12-cluster evaluation cap) has an exact rooftop for house number 974.
    let mut entities = Vec::new();
    let mut addrs = Vec::new();
    let mut postings = Vec::new();
    let mut union_cells = Vec::new();
    for i in 0..16i64 {
        let lat = 45.0 + (i as f64) * 0.15;
        let lon = -73.0 + (i as f64) * 0.15;
        let loc_id = 100 + i;
        let st_id = 200 + i;
        entities.push(ShardInputEntity {
            orig_entity_id: loc_id,
            layer: LAYER_LOCALITY,
            source: 5,
            popularity: 0.6,
            lat,
            lon,
            name: format!("Town{i}"),
            geometry: Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (lon - 0.04, lat - 0.04),
                    (lon + 0.04, lat - 0.04),
                    (lon + 0.04, lat + 0.04),
                    (lon - 0.04, lat + 0.04),
                    (lon - 0.04, lat - 0.04),
                ]),
                vec![],
            ))),
        });
        entities.push(ShardInputEntity {
            orig_entity_id: st_id,
            layer: LAYER_STREET,
            source: 1,
            popularity: 0.75,
            lat,
            lon,
            name: "Rue Beauchemin".into(),
            geometry: Some(Geometry::LineString(LineString::from(vec![
                (lon - 0.002, lat),
                (lon + 0.002, lat),
            ]))),
        });
        let fp = cover_point(lat, lon, 1500.0, 2);
        for &c in fp.cells() {
            union_cells.push(c);
            postings.push((c, st_id));
        }
        if i == 15 {
            addrs.push(ShardInputAddr {
                orig_street_id: st_id,
                housenumber: "974".into(),
                lat,
                lon,
                postcode: "G8K2V9".into(),
                is_parcel: false,
                is_range_anchor: false,
                apn: String::new(),
                to_hn: 0,
            });
        } else {
            addrs.push(ShardInputAddr {
                orig_street_id: st_id,
                housenumber: "10".into(),
                lat,
                lon,
                postcode: String::new(),
                is_parcel: false,
                is_range_anchor: false,
                apn: String::new(),
                to_hn: 0,
            });
        }
    }
    let attr_fp = texspace_spatial::S2Footprint::from_raw_cells(union_cells);
    let attrs = vec![ShardInputAttr {
        norm: normalize_attribute("Rue Beauchemin"),
        idf: 9.5,
        footprint: attr_fp,
        postings,
    }];

    static NEXT_BARE: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "texspace-bare-rooftop-{}-{}.txg",
        std::process::id(),
        NEXT_BARE.fetch_add(1, Ordering::Relaxed),
    ));
    write_shard_txg(&path, "qc", entities, attrs, addrs, Compression::Deflate).unwrap();
    let mut source = MemoryRangeSource::default();
    source.insert("qc.txg", std::fs::read(&path).unwrap());
    std::fs::remove_file(path).unwrap();
    let target = TxgTarget::SingleShard {
        shard_path: "qc.txg".into(),
    };

    let resp = run_sync(&mut TxgCache::new(), &source, |cache| {
        step_search(
            &target,
            cache,
            "974 rue beauchemin",
            &TxgQueryOptions {
                limit: 5,
                ..Default::default()
            },
        )
    })
    .unwrap();
    let top = resp.results.first().expect("rooftop match");
    assert_eq!(top.match_level, "rooftop");
    assert_eq!(
        top.components.as_ref().and_then(|c| c.locality.as_deref()),
        Some("Town15")
    );
}
