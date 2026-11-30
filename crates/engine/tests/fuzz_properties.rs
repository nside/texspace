//! Property-based & adversarial fuzzing suite for `texspace-engine`, `texspace-text`, and
//! `texspace-spatial`:
//! - Malformed/pathological Unicode (combining stacks, bidi overrides, surrogate-adjacent codepoints,
//!   NUL bytes, mixed CJK/Cyrillic/Arabic/Greek/Hebrew/Thai, 10 KB strings).
//! - Worst-case S2 DFS branching & wall-clock deadline bounds (`run_texspace`).
//! - End-to-end engine fuzzing across `query`, `reverse`, `autocomplete`, `structured`, and `nearby`
//!   verifying zero panics, bounded memory/latency, and valid coordinate/confidence invariants.

use std::time::Instant;

use geo::{Geometry, Point};
use texspace_engine::search::run_texspace;
use texspace_engine::{
    execute_nearby, execute_structured, parse_relational_query, Amr, QueryOptions, ReverseOptions,
    SearchConfig, StructuredQuery, TexspaceEngine,
};
use texspace_index::{AttributeRow, BuildConfig, IndexBuilder};
use texspace_ingest::{Layer, RawAddress, RawEntity, Source};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_spatial::{cover_point, S2Footprint};
use texspace_text::romanize::romanize_to_latin_variants;
use texspace_text::{
    decode_full_plus_code, extract_sub_premise, normalize_attribute, parse_direct_coordinate,
    tokenize, Subsequence,
};

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, n: usize) -> usize {
        (self.next_u64() as usize) % n.max(1)
    }
}

const ADVERSARIAL_POOL: &[&str] = &[
    "",
    "   \t\r\n  ",
    "\0\0\0",
    "a\u{0301}\u{0302}\u{0303}\u{0304}\u{0305}\u{0306}\u{0307}\u{0308}",
    "\u{202E}123 Main St\u{202C}, \u{200B}London\u{FEFF}",
    "'; DROP TABLE entities; --",
    "\" OR 1=1 -- /* */",
    "10 Downing Street ((((((London))))))",
    "東京駅 〒100-0005 東京都千代田区丸の内一丁目 1-9-1 地下2階",
    "ул. Тверская 13к2с1, Москва, 125009",
    "شارع التحرير ١٢٣ القاهرة مصر",
    "10 Ερμού, Αθήνα 105 63",
    "דיזנגוף 50 תל אביב",
    "ถนนสุขุมวิท 101 กรุงเทพมหานคร",
    "999999999999999999999999999999999999999 Main St",
    "-999.99999, 999.99999",
    "NaN, Infinity",
    "8Q7XMQJ9+X7",
    "2222+2222",
    "PO Box 0000000000000000000000000000000000",
    "Apt #Suite Floor Unit Bldg Lot Ste Rm Dept",
    "🔥🗺️📍 123 Main St 🏠 San Francisco 🌉",
];

fn random_adversarial_string(rng: &mut XorShift64, max_len: usize) -> String {
    const CHUNKS: &[&str] = &[
        "123", "Main", "St", "Ave", "Rue", "Straße", "東京都", "Москва", "Αθήνα", "القاهرة",
        "(", ")", "[", "]", ",", ";", "-", "/", "\\", "'", "\"", "\0", "\n", "\t", " ",
        "Apt", "Suite", "4B", "PO", "Box", "94112", "SW1A", "2AA", "+", ".", ":",
        "\u{0301}", "\u{200D}", "\u{202E}", "🔥", "ß", "İ", "ﬀ",
    ];
    let n = rng.gen_range(max_len.max(1));
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(CHUNKS[rng.gen_range(CHUNKS.len())]);
    }
    s
}

#[test]
fn fuzz_text_pipeline_never_panics_on_2000_adversarial_inputs() {
    let mut rng = XorShift64(0xCAFE_BABE_1234_5678);
    let mut inputs: Vec<String> = ADVERSARIAL_POOL.iter().map(|s| (*s).to_string()).collect();
    // Include 10 KB pathological inputs
    inputs.push("Main St ".repeat(1400));
    inputs.push("a\u{0301}".repeat(3000));
    inputs.push("(".repeat(500) + "London" + &")".repeat(500));
    for _ in 0..2000 {
        inputs.push(random_adversarial_string(&mut rng, 28));
    }

    for raw in &inputs {
        let norm = normalize_attribute(raw);
        let toks = tokenize(raw);
        let _ = romanize_to_latin_variants(raw);
        let _ = extract_sub_premise(raw, &toks);
        let _ = parse_direct_coordinate(raw);
        let _ = decode_full_plus_code(raw);
        let _ = parse_relational_query(raw);
        assert_eq!(norm, norm.trim());
    }
}

#[test]
fn fuzz_worst_case_s2_dfs_respects_state_depth_and_time_bounds() {
    // Construct 48 mutually-overlapping AMRs covering distinct tokens on the same S2 footprint
    // (worst-case exponential 2^48 branching if unbounded!).
    let shared_fp = cover_point(37.7749, -122.4194, 5_000.0, 12);
    let mut amrs = Vec::new();
    for i in 0..48usize {
        amrs.push(Amr {
            subseq: Subsequence {
                start: i,
                len: 1,
                mask: 1u64 << i,
                text: format!("tok{i}"),
            },
            attr: AttributeRow {
                attr_id: (i + 1) as u32,
                norm: format!("tok{i}"),
                idf: 5.0 + (i as f64) * 0.05,
                entity_count: 10,
                footprint: shared_fp.clone(),
            },
            text_score: 0.95,
            exact: true,
        });
    }

    let cfg = SearchConfig {
        max_states: 350,
        max_solutions: 40,
        max_dfs_micros: 15_000,
        max_depth: 12,
        ..SearchConfig::default()
    };

    let t0 = Instant::now();
    let out = run_texspace(&amrs, &S2Footprint::world(), &cfg);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    assert!(
        out.states_explored <= cfg.max_states,
        "states_explored {} exceeded max_states {}",
        out.states_explored,
        cfg.max_states
    );
    assert!(
        out.interpretations.len() <= cfg.max_solutions,
        "interpretations {} exceeded max_solutions {}",
        out.interpretations.len(),
        cfg.max_solutions
    );
    for interp in &out.interpretations {
        assert!(
            interp.amr_indices.len() <= cfg.max_depth,
            "interpretation depth {} exceeded max_depth {}",
            interp.amr_indices.len(),
            cfg.max_depth
        );
    }
    assert!(
        elapsed_ms < 250.0,
        "worst-case S2 DFS took {:.2} ms (expected well below 250 ms)",
        elapsed_ms
    );
}

#[test]
fn fuzz_end_to_end_engine_queries_and_reverse_invariants() {
    let uniq = format!(
        "texspace_fuzz_db_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let db_path = std::env::temp_dir().join(format!("{uniq}.db"));

    let entities = vec![
        RawEntity {
            source: Source::Wof,
            layer: Layer::Locality,
            source_id: "loc:sf".into(),
            name: "San Francisco".into(),
            shortcode: "SF".into(),
            lat: 37.7749,
            lon: -122.4194,
            popularity: 0.95,
            attributes: vec![normalize_attribute("San Francisco"), normalize_attribute("SF")],
            parents: vec![],
            geometry: Geometry::Point(Point::new(-122.4194, 37.7749)),
            point_radius_m: 8_000.0,
        },
        RawEntity {
            source: Source::Osm,
            layer: Layer::Street,
            source_id: "st:mission".into(),
            name: "Mission Street".into(),
            shortcode: String::new(),
            lat: 37.7599,
            lon: -122.4191,
            popularity: 0.7,
            attributes: vec![normalize_attribute("Mission Street")],
            parents: vec![],
            geometry: Geometry::Point(Point::new(-122.4191, 37.7599)),
            point_radius_m: 1_500.0,
        },
        RawEntity {
            source: Source::Osm,
            layer: Layer::Landmark,
            source_id: "poi:ggb".into(),
            name: "Golden Gate Bridge".into(),
            shortcode: "GGB".into(),
            lat: 37.8199,
            lon: -122.4783,
            popularity: 0.98,
            attributes: vec![normalize_attribute("Golden Gate Bridge"), normalize_attribute("GGB")],
            parents: vec![],
            geometry: Geometry::Point(Point::new(-122.4783, 37.8199)),
            point_radius_m: 500.0,
        },
    ];
    let addresses = vec![RawAddress {
        street_norm: normalize_attribute("Mission Street"),
        street_display: "Mission Street".into(),
        housenumber: "4865".into(),
        lat: 37.72047,
        lon: -122.43765,
        postcode: "94112".into(),
        city: "San Francisco".into(),
    }];

    IndexBuilder::new(BuildConfig::default())
        .build(&db_path, entities, addresses, Vec::new())
        .expect("build mini fuzz db");

    let engine = TexspaceEngine::open(&db_path).expect("open mini fuzz db");
    let opts = QueryOptions::default();
    let mut rng = XorShift64(0xDEAD_BEEF_9988_7766);

    // 1. Adversarial query strings including 10 KB string & mixed scripts
    let mut queries: Vec<String> = ADVERSARIAL_POOL.iter().map(|s| (*s).to_string()).collect();
    queries.push("Mission Street San Francisco ".repeat(300));
    for _ in 0..250 {
        queries.push(random_adversarial_string(&mut rng, 40));
    }

    for q in &queries {
        let resp = engine.query(q, &opts).expect("query must not error on fuzz input");
        for r in &resp.results {
            assert!(is_valid_lat_lon(r.lat, r.lon), "invalid coords for query {q:?}");
            assert!(
                (0.0..=1.0).contains(&r.confidence),
                "confidence out of [0,1] for query {q:?}: {}",
                r.confidence
            );
        }
        let _ = engine.autocomplete(q, &opts).expect("autocomplete must not error");
        if let Some(nq) = parse_relational_query(q) {
            let _ = execute_nearby(&engine, &nq);
        }
    }

    // 2. Adversarial reverse coordinates (NaN, Inf, out-of-range, poles, antimeridian)
    let bad_coords = [
        (f64::NAN, 0.0),
        (0.0, f64::NAN),
        (f64::INFINITY, -122.4),
        (37.7, f64::NEG_INFINITY),
        (91.0, 0.0),
        (-91.0, 0.0),
        (0.0, 181.0),
        (0.0, -181.0),
        (90.0, 180.0),
        (-90.0, -180.0),
        (0.0, 0.0),
        (37.7749, -122.4194),
    ];
    for (la, lo) in bad_coords {
        let rev = engine
            .reverse(la, lo, &ReverseOptions::default())
            .expect("reverse must handle extreme/NaN coords safely");
        if !is_valid_lat_lon(la, lo) {
            assert!(rev.results.is_empty(), "invalid coords ({la}, {lo}) must return empty");
        }
    }

    // 3. Adversarial structured query
    let sq = StructuredQuery {
        housenumber: Some("4865\0".into()),
        unit: Some("Apt 4B".into()),
        street: Some("Mission Street ".repeat(100)),
        locality: Some("San Francisco".into()),
        region: Some("CA".into()),
        postalcode: Some("94112".into()),
        country: Some("US".into()),
        ..StructuredQuery::default()
    };
    let _ = execute_structured(&engine, &sq).expect("structured fuzz must not error");

    let _ = std::fs::remove_file(&db_path);
}
