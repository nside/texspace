use std::path::PathBuf;
use std::sync::OnceLock;

use geo::{Coord, Geometry, LineString, Point, Polygon};
use texspace_engine::ranker::{evaluate_gbdt, RankFeatures};
use texspace_engine::{
    to_compact_search_json, to_pelias_geojson, to_pelias_reverse_geojson, QueryOptions,
    RankingProfile, ReverseOptions, StructuredQuery, TexspaceEngine,
};
use texspace_index::shard::{build_router_db, ShardInput};
use texspace_index::{BuildConfig, IndexBuilder};
use texspace_ingest::{Layer, RawAddress, RawBuilding, RawEntity, RawParcel, Source};
use texspace_spatial::haversine_meters;
use texspace_text::{normalize_attribute, strip_directional_affix};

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

fn street_entity(id: &str, name: &str, extra_attrs: &[&str], pts: &[(f64, f64)]) -> RawEntity {
    let mut attrs = vec![normalize_attribute(name)];
    if let Some(s) = strip_directional_affix(&attrs[0]) {
        attrs.push(s);
    }
    for &e in extra_attrs {
        attrs.push(normalize_attribute(e));
    }
    attrs.sort();
    attrs.dedup();
    let mid = pts[pts.len() / 2];
    RawEntity {
        source: Source::Osm,
        layer: Layer::Street,
        source_id: id.to_string(),
        name: name.to_string(),
        shortcode: String::new(),
        lat: mid.0,
        lon: mid.1,
        popularity: 0.4,
        attributes: attrs,
        parents: Vec::new(),
        geometry: line_geom(pts),
        point_radius_m: 150.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn wof_poly(
    wof_id: i64,
    layer: Layer,
    name: &str,
    shortcode: &str,
    aliases: &[&str],
    lat: f64,
    lon: f64,
    pop: f64,
    parents: Vec<i64>,
    bbox: (f64, f64, f64, f64),
) -> RawEntity {
    let mut attrs = vec![normalize_attribute(name)];
    if !shortcode.is_empty() {
        attrs.push(normalize_attribute(shortcode));
    }
    for &a in aliases {
        attrs.push(normalize_attribute(a));
    }
    attrs.sort();
    attrs.dedup();
    RawEntity {
        source: Source::Wof,
        layer,
        source_id: format!("wof:{wof_id}"),
        name: name.to_string(),
        shortcode: shortcode.to_string(),
        lat,
        lon,
        popularity: pop,
        attributes: attrs,
        parents,
        geometry: rect_poly(bbox.0, bbox.1, bbox.2, bbox.3),
        point_radius_m: layer.default_point_radius_m(),
    }
}

fn landmark_point(id: &str, name: &str, aliases: &[&str], lat: f64, lon: f64) -> RawEntity {
    let mut attrs = vec![normalize_attribute(name)];
    for &a in aliases {
        attrs.push(normalize_attribute(a));
    }
    attrs.sort();
    attrs.dedup();
    RawEntity {
        source: Source::Geonames,
        layer: Layer::Landmark,
        source_id: id.to_string(),
        name: name.to_string(),
        shortcode: String::new(),
        lat,
        lon,
        popularity: 0.5,
        attributes: attrs,
        parents: Vec::new(),
        geometry: Geometry::Point(Point::new(lon, lat)),
        point_radius_m: 300.0,
    }
}

/// Build a hermetic 2-shard (CA + HI) vertically + horizontally partitioned index in temp dir once.
fn partitioned_fixture_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("texspace3_reg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ca_dir = base.join("shards/ca");
        let hi_dir = base.join("shards/hi");
        std::fs::create_dir_all(&ca_dir).unwrap();
        std::fs::create_dir_all(&hi_dir).unwrap();

        // --- California Shard ---
        let ca_entities = vec![
            wof_poly(85633793, Layer::Country, "United States", "US", &["USA"], 39.8, -98.5, 0.95, vec![], (24.0, -125.0, 50.0, -66.0)),
            wof_poly(85688637, Layer::Region, "California", "CA", &[], 37.2, -119.5, 0.90, vec![85633793], (32.4, -124.6, 42.1, -114.0)),
            wof_poly(85922583, Layer::Locality, "San Francisco", "SF", &["San Fran"], 37.7780, -122.4313, 0.80, vec![85688637, 85633793], (37.70, -122.52, 37.82, -122.35)),
            wof_poly(85921881, Layer::Locality, "Oakland", "", &[], 37.7852, -122.1978, 0.72, vec![85688637, 85633793], (37.72, -122.32, 37.87, -122.12)),
            wof_poly(85922351, Layer::Locality, "Palo Alto", "", &[], 37.4312, -122.1273, 0.65, vec![85688637, 85633793], (37.39, -122.20, 37.47, -122.10)),
            wof_poly(85922352, Layer::Locality, "Menlo Park", "", &[], 37.4530, -122.1817, 0.58, vec![85688637, 85633793], (37.445, -122.22, 37.49, -122.14)),
            wof_poly(85922353, Layer::Locality, "Mountain View", "", &[], 37.4050, -122.0800, 0.62, vec![85688637, 85633793], (37.36, -122.12, 37.44, -122.04)),
            wof_poly(85923517, Layer::Locality, "Los Angeles", "LA", &[], 34.0551, -118.2570, 0.88, vec![85688637, 85633793], (33.90, -118.55, 34.25, -118.10)),
            wof_poly(85922227, Layer::Locality, "San Diego", "", &[], 32.7279, -117.1553, 0.82, vec![85688637, 85633793], (32.60, -117.30, 32.90, -117.00)),
            wof_poly(1108830809, Layer::Macrohood, "Mission District", "", &[], 37.7594, -122.4146, 0.35, vec![85922583, 85688637, 85633793], (37.748, -122.426, 37.770, -122.405)),
            wof_poly(554784676, Layer::PostalCode, "94112", "", &[], 37.7205, -122.4430, 0.40, vec![85922583, 85688637, 85633793], (37.708, -122.460, 37.734, -122.425)),
            wof_poly(554784677, Layer::PostalCode, "94114", "", &[], 37.7580, -122.4350, 0.40, vec![85922583, 85688637, 85633793], (37.750, -122.450, 37.770, -122.425)),
            wof_poly(554784727, Layer::PostalCode, "94301", "", &[], 37.4441, -122.1499, 0.40, vec![85922351, 85688637, 85633793], (37.435, -122.170, 37.458, -122.135)),
            // Streets
            street_entity("osm:s1", "Ocean Avenue", &[], &[(37.7318, -122.4950), (37.7318, -122.4880)]),
            street_entity("osm:s2", "Mission Street", &[], &[(37.7180, -122.4400), (37.7230, -122.4360)]),
            street_entity("osm:s3", "Market Street", &[], &[(37.7600, -122.4450), (37.7640, -122.4330)]),
            street_entity("osm:s4", "University Avenue", &[], &[(37.4480, -122.1600), (37.4500, -122.1560)]),
            street_entity("osm:s5", "Amphitheatre Parkway", &[], &[(37.4210, -122.0880), (37.4240, -122.0830)]),
            street_entity("osm:s6", "Hollywood Boulevard", &[], &[(34.1015, -118.3450), (34.1015, -118.3320)]),
            street_entity("osm:s7", "North Highland Avenue", &[], &[(34.0980, -118.3387), (34.1050, -118.3387)]),
            street_entity("osm:s8", "El Camino Real", &[], &[(37.4350, -122.1650), (37.4450, -122.1600)]),
            // Landmarks / trap entities
            landmark_point("gn:sd_bp", "Balboa Park", &[], 32.7317, -117.1470),
            landmark_point("gn:sf_bp", "Balboa Park", &[], 37.7249, -122.4455),
            landmark_point("osm:pa_st", "Palo Alto", &[], 37.4435, -122.1652),
            // Regression trap: Spanish "Ave" on a neighbourhood must never hijack street suffix queries
            wof_poly(999001, Layer::Neighbourhood, "Birds", "", &["Ave"], 37.5675, -122.2576, 0.30, vec![85688637, 85633793], (37.560, -122.265, 37.575, -122.250)),
            // Regression traps: Pasadena locality + obscure bare street named "Pasadena"
            // + wide 18km LA arterial ("South Vermont Avenue") where address is >10km from midpoint
            // + fake-street trap ("Old San Francisco Road") + spatial-rescue trap (Oakland 94611 Manor Dr vs remote Maro Dr)
            wof_poly(85923599, Layer::Locality, "Pasadena", "", &[], 34.1478, -118.1445, 0.72, vec![85688637, 85633793], (34.11, -118.20, 34.19, -118.08)),
            wof_poly(554784999, Layer::PostalCode, "94611", "", &[], 37.8260, -122.2300, 0.40, vec![85922585, 85688637, 85633793], (37.80, -122.27, 37.86, -122.19)),
            wof_poly(85922661, Layer::Locality, "Fresno", "", &[], 36.7500, -119.7700, 0.75, vec![85688637, 85633793], (36.68, -119.88, 36.86, -119.68)),
            wof_poly(554784901, Layer::PostalCode, "90015", "", &[], 34.0360, -118.2640, 0.40, vec![85923517, 85688637, 85633793], (34.025, -118.285, 34.050, -118.245)),
            wof_poly(554784926, Layer::PostalCode, "93726", "", &[], 36.7940, -119.7790, 0.40, vec![85922661, 85688637, 85633793], (36.775, -119.805, 36.815, -119.750)),
            street_entity("osm:s_pas_bare", "Pasadena", &[], &[(33.7318, -117.7630), (33.7320, -117.7625)]),
            street_entity("osm:s_vermont", "South Vermont Avenue", &[], &[(33.8900, -118.2919), (33.9800, -118.2919), (34.0700, -118.2919)]),
            street_entity("osm:s_old_sf", "Old San Francisco Road", &[], &[(37.3680, -122.0300), (37.3685, -122.0200)]),
            street_entity("osm:s_manor", "Manor Drive", &[], &[(37.8250, -122.2320), (37.8270, -122.2280)]),
            street_entity("osm:s_maro", "Maro Drive", &[], &[(37.3400, -121.8400), (37.3420, -121.8360)]),
            // Directional concordance fixtures (West vs East Washington Blvd in LA 90015)
            street_entity("osm:s_w_wash", "West Washington Boulevard", &[], &[(34.0365, -118.2780), (34.0365, -118.2660)]),
            street_entity("osm:s_e_wash", "East Washington Boulevard", &[], &[(34.0315, -118.2620), (34.0315, -118.2500)]),
            // Suffix-omitted & wrong-suffix local street rescue fixtures in Fresno
            street_entity("osm:s_saginaw", "West Saginaw Way", &[], &[(36.7870, -119.8180), (36.7870, -119.8020)]),
            street_entity("osm:s_augusta", "North Augusta Street", &[], &[(36.7900, -119.7790), (36.8000, -119.7790)]),
            // Outlier-filtered interpolation & numbered-street digit-lock fixtures in Oakland
            street_entity("osm:s_e10th", "East 10th Street", &[], &[(37.7948, -122.2584), (37.7944, -122.2568)]),
            street_entity("osm:s_31st", "31st Street", &[], &[(37.8210, -122.2770), (37.8220, -122.2750)]),
            street_entity("osm:s_41st", "41st Street", &[], &[(37.8315, -122.2740), (37.8317, -122.2720)]),
            // Building-snapped rooftop interpolation & Double Metaphone phonetic fixtures
            street_entity("osm:s_elm_snap", "Elmwood Avenue", &[], &[(37.4520, -122.1550), (37.4520, -122.1510)]),
            street_entity("osm:s_fillmore", "Fillmore Street", &[], &[(37.7560, -122.4330), (37.7620, -122.4330)]),
            street_entity("osm:s_castro", "Castro Street", &[], &[(37.7580, -122.4350), (37.7660, -122.4350)]),
            // Nearby / relational search fixtures around SF (north vs south hospital & coffee)
            landmark_point("osm:hosp_north", "UCSF Medical Center", &["ucsf hospital"], 37.7680, -122.4350),
            landmark_point("osm:hosp_south", "St Luke Hospital", &[], 37.7490, -122.4350),
            landmark_point("osm:coffee_1", "Mission Coffee Roasters", &[], 37.7225, -122.4375),
            // Focus-scoped POI rescue fixtures (Fresno campus vs remote partial-match school)
            RawEntity {
                source: Source::Osm,
                layer: Layer::Campus,
                source_id: "osm:dewolf_hs".into(),
                name: "Dewolf Continuation High School".into(),
                shortcode: String::new(),
                lat: 36.7688,
                lon: -119.7870,
                popularity: 0.45,
                attributes: vec!["dewolf continuation high school".into()],
                parents: Vec::new(),
                geometry: Geometry::Point(Point::new(-119.7870, 36.7688)),
                point_radius_m: 300.0,
            },
            landmark_point("gn:remote_cont_hs", "Continuation High School", &["continuation high"], 37.9682, -122.3245),
        ];
        // Add 55 "Pasadena <k> Street" extensions to stress trigram tie-breaking on "Pasdena"
        let mut ca_entities = ca_entities;
        for k in 1..=55 {
            ca_entities.push(street_entity(
                &format!("osm:s_pas_ext_{k}"),
                &format!("Pasadena Ext{k} Street"),
                &[],
                &[(34.12 + (k as f64) * 0.0005, -118.15), (34.12 + (k as f64) * 0.0005, -118.14)],
            ));
        }

        let ca_addresses = vec![
            RawAddress { street_norm: "mission st".into(), street_display: "Mission Street".into(), housenumber: "4865".into(), lat: 37.72047, lon: -122.43765, postcode: "94112".into(), city: "San Francisco".into() },
            RawAddress { street_norm: "market st".into(), street_display: "Market Street".into(), housenumber: "3042".into(), lat: 37.76129, lon: -122.44217, postcode: "94114".into(), city: "San Francisco".into() },
            RawAddress { street_norm: "amphitheatre pkwy".into(), street_display: "Amphitheatre Parkway".into(), housenumber: "1600".into(), lat: 37.42230, lon: -122.08565, postcode: "94043".into(), city: "Mountain View".into() },
            // Address 10km north of South Vermont Ave midpoint (must NOT be dropped by focus-centroid check!)
            RawAddress { street_norm: "s vermont ave".into(), street_display: "South Vermont Avenue".into(), housenumber: "505".into(), lat: 34.06500, lon: -118.29190, postcode: "90020".into(), city: "Los Angeles".into() },
            // Fake-street trap + spatial-constrained fuzzy rescue trap
            RawAddress { street_norm: "old san francisco rd".into(), street_display: "Old San Francisco Road".into(), housenumber: "421".into(), lat: 37.3682, lon: -122.0274, postcode: "94086".into(), city: "Sunnyvale".into() },
            RawAddress { street_norm: "manor dr".into(), street_display: "Manor Drive".into(), housenumber: "46".into(), lat: 37.8260, lon: -122.2300, postcode: "94611".into(), city: "Oakland".into() },
            RawAddress { street_norm: "maro dr".into(), street_display: "Maro Drive".into(), housenumber: "46".into(), lat: 37.3410, lon: -121.8380, postcode: "95127".into(), city: "San Jose".into() },
            // Two University Ave anchors (550 and 560) with NO 552 -> tests interpolation fallback!
            RawAddress { street_norm: "university ave".into(), street_display: "University Avenue".into(), housenumber: "550".into(), lat: 37.44880, lon: -122.15900, postcode: "94301".into(), city: "Palo Alto".into() },
            RawAddress { street_norm: "university ave".into(), street_display: "University Avenue".into(), housenumber: "560".into(), lat: 37.44980, lon: -122.15700, postcode: "94301".into(), city: "Palo Alto".into() },
            // West vs East Washington Blvd directional concordance addresses
            RawAddress { street_norm: "w washington blvd".into(), street_display: "West Washington Boulevard".into(), housenumber: "509".into(), lat: 34.03650, lon: -118.27050, postcode: "90015".into(), city: "Los Angeles".into() },
            RawAddress { street_norm: "e washington blvd".into(), street_display: "East Washington Boulevard".into(), housenumber: "509".into(), lat: 34.03150, lon: -118.25700, postcode: "90015".into(), city: "Los Angeles".into() },
            // Suffix-omitted & wrong-suffix local rescue addresses
            RawAddress { street_norm: "w saginaw way".into(), street_display: "West Saginaw Way".into(), housenumber: "525".into(), lat: 36.78705, lon: -119.81100, postcode: "93705".into(), city: "Fresno".into() },
            RawAddress { street_norm: "n augusta st".into(), street_display: "North Augusta Street".into(), housenumber: "4140".into(), lat: 36.79485, lon: -119.77915, postcode: "93726".into(), city: "Fresno".into() },
            // Outlier spike (320 placed 3km away!) between good anchors 301, 402, 406 on East 10th Street
            RawAddress { street_norm: "e 10th st".into(), street_display: "East 10th Street".into(), housenumber: "301".into(), lat: 37.79474, lon: -122.25817, postcode: "94606".into(), city: "Oakland".into() },
            RawAddress { street_norm: "e 10th st".into(), street_display: "East 10th Street".into(), housenumber: "320".into(), lat: 37.77563, lon: -122.23402, postcode: "94606".into(), city: "Oakland".into() },
            RawAddress { street_norm: "e 10th st".into(), street_display: "East 10th Street".into(), housenumber: "402".into(), lat: 37.79452, lon: -122.25722, postcode: "94606".into(), city: "Oakland".into() },
            RawAddress { street_norm: "e 10th st".into(), street_display: "East 10th Street".into(), housenumber: "406".into(), lat: 37.79448, lon: -122.25714, postcode: "94606".into(), city: "Oakland".into() },
            // Numbered-street digit-lock trap (31st St interpolated vs 41st St exact 892)
            RawAddress { street_norm: "31st st".into(), street_display: "31st Street".into(), housenumber: "800".into(), lat: 37.82110, lon: -122.27680, postcode: "94608".into(), city: "Oakland".into() },
            RawAddress { street_norm: "31st st".into(), street_display: "31st Street".into(), housenumber: "900".into(), lat: 37.82190, lon: -122.27520, postcode: "94608".into(), city: "Oakland".into() },
            RawAddress { street_norm: "41st st".into(), street_display: "41st Street".into(), housenumber: "892".into(), lat: 37.83161, lon: -122.27312, postcode: "94608".into(), city: "Oakland".into() },
            // Building-snapped rooftop interpolation anchors (100 & 120 -> 110 snaps to building at 37.45218, -122.15300)
            RawAddress { street_norm: "elmwood ave".into(), street_display: "Elmwood Avenue".into(), housenumber: "100".into(), lat: 37.45200, lon: -122.15400, postcode: "94301".into(), city: "Palo Alto".into() },
            RawAddress { street_norm: "elmwood ave".into(), street_display: "Elmwood Avenue".into(), housenumber: "120".into(), lat: 37.45200, lon: -122.15200, postcode: "94301".into(), city: "Palo Alto".into() },
            // Phonetic rescue fixture (`"1500 Filmore St SanFrancisco 94114"` -> `"Fillmore Street"`)
            RawAddress { street_norm: "fillmore st".into(), street_display: "Fillmore Street".into(), housenumber: "1500".into(), lat: 37.75850, lon: -122.43300, postcode: "94114".into(), city: "San Francisco".into() },
        ];

        let ca_core = ca_dir.join("core.db");
        IndexBuilder::new(BuildConfig::default())
            .build(&ca_core, ca_entities, ca_addresses, vec![])
            .unwrap();

        let ca_parcels = vec![
            RawParcel {
                apn_norm: "7261001".into(),
                apn_display: "7261-001".into(),
                street_norm: Some("ocean ave".into()),
                street_display: Some("Ocean Avenue".into()),
                from_number: Some("4501".into()),
                to_number: Some("4501".into()),
                lat: 37.73184,
                lon: -122.49169,
                postcode: "94132".into(),
                geometry: rect_poly(37.73179, -122.49185, 37.73189, -122.49152),
            },
            RawParcel {
                apn_norm: "6272015b".into(),
                apn_display: "6272-015B".into(),
                street_norm: Some("mission st".into()),
                street_display: Some("Mission Street".into()),
                from_number: Some("4865".into()),
                to_number: Some("4865".into()),
                lat: 37.72047,
                lon: -122.43765,
                postcode: "94112".into(),
                geometry: rect_poly(37.72042, -122.43772, 37.72052, -122.43758),
            },
        ];
        let ca_parcels_db = ca_dir.join("parcels.db");
        IndexBuilder::build_parcels_db(&ca_core, &ca_parcels_db, ca_parcels).unwrap();

        // Build vertically partitioned `buildings.db` sidecar for CA (tests Tier-2.5 rooftop snapping!)
        let ca_buildings = vec![
            RawBuilding {
                lat: 37.45218,
                lon: -122.15300,
                area_m2: 185.0,
            },
            RawBuilding {
                lat: 37.45208,
                lon: -122.15300,
                area_m2: 18.0, // tiny backyard shed — must prefer real building (185 m²) over shed!
            },
        ];
        IndexBuilder::build_buildings_db(&ca_dir.join("buildings.db"), &ca_buildings).unwrap();

        // --- Hawaii Shard ---
        let hi_entities = vec![
            wof_poly(85633793, Layer::Country, "United States", "US", &["USA"], 39.8, -98.5, 0.95, vec![], (18.0, -161.0, 50.0, -66.0)),
            wof_poly(85688671, Layer::Region, "Hawaii", "HI", &["Hawaiʻi", "Hawai‘i"], 20.8, -156.5, 0.85, vec![85633793], (18.8, -160.3, 22.3, -154.7)),
            wof_poly(85937601, Layer::Locality, "Honolulu", "", &[], 21.3306, -157.8372, 0.78, vec![85688671, 85633793], (21.24, -157.96, 21.41, -157.75)),
            wof_poly(85854131, Layer::Neighbourhood, "Waikiki", "", &[], 21.2795, -157.8324, 0.55, vec![85937601, 85688671, 85633793], (21.270, -157.845, 21.290, -157.818)),
            wof_poly(85937585, Layer::Locality, "Kāneʻohe", "", &["Kaneohe"], 21.4057, -157.7894, 0.55, vec![85688671, 85633793], (21.38, -157.82, 21.43, -157.76)),
            wof_poly(85937587, Layer::Locality, "Kailua", "", &[], 21.3946, -157.7316, 0.56, vec![85688671, 85633793], (21.36, -157.77, 21.43, -157.70)),
            wof_poly(85937433, Layer::Locality, "Kailua", "", &["Kailua-Kona", "Kona"], 19.6637, -155.9439, 0.52, vec![85688671, 85633793], (19.60, -156.02, 19.72, -155.90)),
            street_entity("osm:hi_h1", "Queen Liliʻuokalani Freeway", &["I H-1", "h 1", "h1"], &[(21.300, -157.880), (21.335, -157.820)]),
            street_entity("osm:hi_kal", "Kalākaua Avenue", &[], &[(21.275, -157.833), (21.282, -157.824)]),
            street_entity("osm:hi_sea", "Seaside Avenue", &[], &[(21.276, -157.8285), (21.282, -157.8285)]),
            street_entity("osm:hi_kaa", "Kaahumanu Street", &[], &[(21.385, -157.955), (21.395, -157.945)]),
        ];
        let hi_addresses = vec![RawAddress {
            street_norm: "kaahumanu st".into(),
            street_display: "Kaahumanu Street".into(),
            housenumber: "981234".into(),
            lat: 21.39012,
            lon: -157.95012,
            postcode: "96782".into(),
            city: "Honolulu".into(),
        }];
        let hi_core = hi_dir.join("core.db");
        IndexBuilder::new(BuildConfig::default())
            .build(&hi_core, hi_entities, hi_addresses, vec![])
            .unwrap();

        let hi_parcels = vec![RawParcel {
            apn_norm: "121010042".into(),
            apn_display: "1-2-1-010:042".into(),
            street_norm: None,
            street_display: None,
            from_number: None,
            to_number: None,
            lat: 21.31021,
            lon: -157.85974,
            postcode: "96813".into(),
            geometry: rect_poly(21.3100, -157.8600, 21.3104, -157.8595),
        }];
        let hi_parcels_db = hi_dir.join("parcels.db");
        IndexBuilder::build_parcels_db(&hi_core, &hi_parcels_db, hi_parcels).unwrap();

        // Build global router.db across both shards
        let router_path = base.join("router.db");
        build_router_db(
            &[
                ShardInput { name: "ca".into(), core_path: ca_core, parcels_path: Some(ca_parcels_db) },
                ShardInput { name: "hi".into(), core_path: hi_core, parcels_path: Some(hi_parcels_db) },
            ],
            &router_path,
        )
        .unwrap();

        base
    })
}

fn engine() -> TexspaceEngine {
    TexspaceEngine::open(partitioned_fixture_dir()).unwrap()
}

fn query_explain(q: &str) -> texspace_engine::SearchResponse {
    engine()
        .query(
            q,
            &QueryOptions {
                limit: 5,
                explain: true,
                ..QueryOptions::default()
            },
        )
        .unwrap()
}

#[test]
fn exact_parcel_hit_returns_apn_polygon_and_routes_to_single_shard() {
    let resp = query_explain("4501 Ocean Ave San Francisco");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "parcel");
    assert_eq!(top.apn.as_deref(), Some("7261-001"));
    assert!(top.parcel_geometry.is_some());
    assert!(haversine_meters(top.lat, top.lon, 37.73184, -122.49169) < 20.0);
    assert_eq!(resp.explain.unwrap().routed_shards, vec!["ca"]);
}

#[test]
fn direct_apn_and_hawaii_tmk_route_to_exact_shard() {
    let ca_resp = query_explain("7261-001");
    assert_eq!(ca_resp.results[0].match_type, "parcel_apn");
    assert_eq!(ca_resp.results[0].apn.as_deref(), Some("7261-001"));
    assert!(ca_resp.results[0].parcel_geometry.is_some());
    assert_eq!(ca_resp.explain.unwrap().routed_shards, vec!["ca"]);

    let hi_resp = query_explain("TMK 1-2-1-010:042 Honolulu");
    assert_eq!(hi_resp.results[0].match_type, "parcel_apn");
    assert_eq!(hi_resp.results[0].apn.as_deref(), Some("1-2-1-010:042"));
    assert!(hi_resp.results[0].parcel_geometry.is_some());
    assert_eq!(hi_resp.explain.unwrap().routed_shards, vec!["hi"]);
}

#[test]
fn exact_address_fallback_when_no_parcel_loaded() {
    let resp = query_explain("1600 Amphitheatre Pkwy Mountain View CA");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert!(top.apn.is_none());
    assert!(haversine_meters(top.lat, top.lon, 37.42230, -122.08565) < 20.0);
}

#[test]
fn street_interpolation_fallback_when_no_parcel_or_exact_address() {
    // Anchors exist at 550 (37.4488, -122.1590) and 560 (37.4498, -122.1570).
    // Target 552 => t = 0.2 => (37.4490, -122.1586).
    let resp = query_explain("552 University Ave Palo Alto 94301");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "interpolated");
    assert!(
        haversine_meters(top.lat, top.lon, 37.4490, -122.1586) < 25.0,
        "unexpected interpolated coords ({}, {})",
        top.lat,
        top.lon
    );
}

#[test]
fn conflicting_city_same_shard_and_cross_shard() {
    for q in [
        "4865 Mission St 94112 Oakland",
        "4865 Mission St 94112 Honolulu",
    ] {
        let resp = query_explain(q);
        let top = &resp.results[0];
        assert_eq!(top.match_type, "parcel", "failed for query: {q}");
        assert!(
            haversine_meters(top.lat, top.lon, 37.72047, -122.43765) < 25.0,
            "wrong location for {q}: {:?}",
            top
        );
    }
}

#[test]
fn typo_and_transposed_zip_address() {
    let resp = query_explain("94114 San Fransisco 3042 Markett Street");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert!(haversine_meters(top.lat, top.lon, 37.76129, -122.44217) < 25.0);
}

#[test]
fn cross_street_directional_omission_and_typo() {
    let resp = query_explain("places near Hollwood Blvd and Highland Ave Los Angeles");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "intersection");
    assert!(
        haversine_meters(top.lat, top.lon, 34.1015, -118.3387) < 50.0,
        "got {:?}",
        top
    );
}

#[test]
fn content_word_typo_not_broken_by_abbreviation() {
    let resp = query_explain("550 Univrsity Ave 94301 Menlo Park");
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert!(haversine_meters(top.lat, top.lon, 37.4488, -122.1590) < 25.0);
}

#[test]
fn bare_street_suffix_never_matches_spanish_birds_noise() {
    let resp = query_explain("Kalakaua Ave and Seaside Ave Waikiki");
    assert_eq!(resp.results[0].match_type, "intersection");
    assert!(!resp.results.iter().any(|r| r.name == "Birds"));
}

#[test]
fn specificity_beats_enclosing_city_and_landmark_station() {
    let r1 = query_explain("Mission District San Francisco");
    assert_eq!(r1.results[0].name, "Mission District");
    assert!(!r1.results[0].label.contains("EU"));

    let r2 = query_explain("El Camino Real Palo Alto");
    assert_eq!(r2.results[0].name, "El Camino Real");
}

#[test]
fn hawaiian_diacritics_and_ih1_route_to_hawaii_shard() {
    let r1 = query_explain("Kāneʻohe, Hawaiʻi");
    assert!(haversine_meters(r1.results[0].lat, r1.results[0].lon, 21.4057, -157.7894) < 50.0);
    assert_eq!(r1.explain.unwrap().routed_shards, vec!["hi"]);

    let r2 = query_explain("H-1 in Honolulu");
    assert_eq!(r2.results[0].name, "Queen Liliʻuokalani Freeway");
    assert_eq!(r2.explain.unwrap().routed_shards, vec!["hi"]);
}

#[test]
fn cross_region_and_island_disambiguation() {
    let sd = query_explain("Balboa Park San Diego");
    assert!(haversine_meters(sd.results[0].lat, sd.results[0].lon, 32.7317, -117.1470) < 50.0);

    let sf = query_explain("Balboa Park SF");
    assert!(haversine_meters(sf.results[0].lat, sf.results[0].lon, 37.7249, -122.4455) < 50.0);

    let kona = query_explain("Kailua Kona HI");
    assert!(haversine_meters(kona.results[0].lat, kona.results[0].lon, 19.6637, -155.9439) < 50.0);
}

#[test]
fn boundary_rect_restricts_routing_and_pelias_geojson_includes_parcel_geometry() {
    let resp = engine()
        .query(
            "4501 Ocean Ave San Francisco",
            &QueryOptions {
                limit: 3,
                boundary_rect: Some((37.0, -123.0, 38.5, -121.5)),
                explain: true,
                ..QueryOptions::default()
            },
        )
        .unwrap();
    assert_eq!(resp.explain.as_ref().unwrap().routed_shards, vec!["ca"]);
    let gj = to_pelias_geojson(&resp);
    let feat = &gj["features"][0];
    assert_eq!(feat["properties"]["match_type"], "parcel");
    assert_eq!(feat["properties"]["apn"], "7261-001");
    assert_eq!(feat["properties"]["parcel_geometry"]["type"], "Polygon");
}

#[test]
fn wide_focus_long_street_address_survives_s2_focus_check() {
    let resp = query_explain("505 South Vermont Ave, Los Angeles, CA");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert_eq!(top.housenumber.as_deref(), Some("505"));
    assert!(haversine_meters(top.lat, top.lon, 34.0650, -118.2919) < 25.0);
}

#[test]
fn street_suffix_typo_recovers_canonical_street() {
    let resp = query_explain("4865 Mission Streat San Francisco 94112");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "parcel");
    assert_eq!(top.apn.as_deref(), Some("6272-015B"));
}

#[test]
fn dense_trigram_tiebreak_and_bare_street_never_shadows_city() {
    let resp = query_explain("Pasdena California");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.name, "Pasadena");
    assert_eq!(top.layer, Layer::Locality);
    assert!(haversine_meters(top.lat, top.lon, 34.1478, -118.1445) < 50.0);
}

#[test]
fn fake_street_never_hallucinates_address_on_city_road() {
    let resp = query_explain("421 Zylophonix Blvd, San Francisco, CA 94112");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    // Must NOT attach house number 421 to "Old San Francisco Road" — must fall back honestly to ZIP 94112
    assert_eq!(top.match_type, "entity");
    assert_eq!(top.layer, Layer::PostalCode);
    assert_eq!(top.name, "94112");
}

#[test]
fn hash_unit_marker_does_not_hijack_house_number() {
    let resp = query_explain("4865 Mission St #305, San Francisco, CA 94112");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "parcel");
    assert_eq!(top.housenumber.as_deref(), Some("4865"));
    assert_eq!(top.apn.as_deref(), Some("6272-015B"));
}

#[test]
fn spatial_constrained_local_fuzzy_rescue_beats_remote_drop_zip_address() {
    let resp = query_explain("Oakland CA 94611 46 Manro Dr");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert_eq!(top.housenumber.as_deref(), Some("46"));
    assert!(
        haversine_meters(top.lat, top.lon, 37.8260, -122.2300) < 50.0,
        "expected Oakland 46 Manor Dr, got {} ({}, {})",
        top.label,
        top.lat,
        top.lon
    );
}

#[test]
fn directional_concordance_prefers_west_over_east_on_fuzzy_street() {
    let resp = query_explain("90015 Los Angeles 509 W Washngton Blvd");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "address");
    assert_eq!(top.name, "509 West Washington Boulevard");
    assert!(
        haversine_meters(top.lat, top.lon, 34.03650, -118.27050) < 25.0,
        "expected 509 W Washington Blvd, got {} ({}, {})",
        top.name,
        top.lat,
        top.lon
    );
}

#[test]
fn suffix_omitted_and_wrong_suffix_local_street_rescue() {
    let r1 = query_explain("525 West Saginaw, Fresno, CA");
    assert!(!r1.results.is_empty());
    assert_eq!(r1.results[0].match_type, "address");
    assert_eq!(r1.results[0].name, "525 West Saginaw Way");
    assert!(haversine_meters(r1.results[0].lat, r1.results[0].lon, 36.78705, -119.81100) < 25.0);

    let r2 = query_explain("4140 North Augusta Ave 93726");
    assert!(!r2.results.is_empty());
    assert_eq!(r2.results[0].match_type, "address");
    assert_eq!(r2.results[0].name, "4140 North Augusta Street");
    assert!(haversine_meters(r2.results[0].lat, r2.results[0].lon, 36.79485, -119.77915) < 25.0);
}

#[test]
fn alphanumeric_and_split_unit_letter_house_number_fallback() {
    let r1 = query_explain("3042C Market Street San Francisco 94114");
    assert!(!r1.results.is_empty());
    assert_eq!(r1.results[0].match_type, "address");
    assert!(haversine_meters(r1.results[0].lat, r1.results[0].lon, 37.76129, -122.44217) < 25.0);

    let r2 = query_explain("4865 B Mission St San Francisco 94112");
    assert!(!r2.results.is_empty());
    assert_eq!(r2.results[0].match_type, "parcel");
    assert_eq!(r2.results[0].apn.as_deref(), Some("6272-015B"));
}

#[test]
fn outlier_filtered_interpolation_and_zero_impossible_number_abstention() {
    // 320 is a 3km outlier spike; 314 must reject it and interpolate cleanly between 301 and 402.
    let r = query_explain("314 East Tenth St., Oakland, CA");
    assert!(!r.results.is_empty());
    assert_eq!(r.results[0].match_type, "interpolated");
    assert!(
        haversine_meters(r.results[0].lat, r.results[0].lon, 37.79471, -122.25805) < 80.0,
        "outlier contaminated interpolation: ({}, {})",
        r.results[0].lat,
        r.results[0].lon
    );

    // Zero & impossible house numbers must never interpolate or hallucinate an address.
    for bad in [
        "00000 East Tenth St., Oakland, CA",
        "999999 East Tenth St., Oakland, CA",
    ] {
        let br = query_explain(bad);
        assert!(!br.results.is_empty());
        assert_eq!(
            br.results[0].match_type, "entity",
            "hallucinated address for {bad}: {:?}",
            br.results[0]
        );
    }
}

#[test]
fn numeric_digit_lock_never_swaps_numbered_streets() {
    let resp = query_explain("892 31st St Apt A, Oakland, CA");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "interpolated");
    assert_eq!(top.name, "892 31st Street");
    assert!(
        haversine_meters(top.lat, top.lon, 37.82184, -122.27533) < 50.0,
        "wrongly swapped numbered street: {} ({}, {})",
        top.name,
        top.lat,
        top.lon
    );
}

#[test]
fn focus_scoped_poi_rescue_beats_remote_partial_match_without_hallucinating() {
    let r = query_explain("Dewolf Continuation High, Fresno, CA");
    assert!(!r.results.is_empty());
    assert_eq!(r.results[0].name, "Dewolf Continuation High School");
    assert!(
        haversine_meters(r.results[0].lat, r.results[0].lon, 36.7688, -119.7870) < 50.0,
        "expected Fresno Dewolf HS, got {} ({}, {})",
        r.results[0].name,
        r.results[0].lat,
        r.results[0].lon
    );

    // Non-existent POI inside Fresno must NEVER hallucinate an unrelated local school.
    let neg = query_explain("Quantum Unicorn Observatory, Fresno, CA");
    assert!(!neg.results.is_empty());
    assert_eq!(neg.results[0].layer, Layer::Locality);
    assert_eq!(neg.results[0].name, "Fresno");
}

#[test]
fn building_snapped_rooftop_interpolation_prefers_building_over_centerline_and_shed() {
    // 110 Elmwood Ave interpolates to centerline (37.45200, -122.15300) and snaps onto the
    // 185 m² building rooftop (37.45218, -122.15300) in `buildings.db` rather than the tiny 18 m² shed.
    let resp = query_explain("110 Elmwood Ave Palo Alto 94301");
    assert!(!resp.results.is_empty());
    let top = &resp.results[0];
    assert_eq!(top.match_type, "interpolated");
    assert!(
        haversine_meters(top.lat, top.lon, 37.45218, -122.15300) < 5.0,
        "expected building rooftop snap (37.45218, -122.15300), got ({}, {})",
        top.lat,
        top.lon
    );
}

#[test]
fn reverse_geocoding_parcel_pip_exact_address_and_pelias_geojson() {
    // 1. Exact SF parcel polygon PIP -> routed strictly to CA shard, distance 0.0m, full hierarchy.
    let sf = engine()
        .reverse(37.72047, -122.43765, &ReverseOptions::default())
        .unwrap();
    assert_eq!(sf.routed_shards, vec!["ca"]);
    assert!(!sf.results.is_empty());
    assert_eq!(sf.results[0].match_type, "parcel");
    assert_eq!(sf.results[0].apn.as_deref(), Some("6272-015B"));
    assert_eq!(sf.results[0].distance_m, 0.0);
    assert_eq!(sf.results[0].hierarchy.locality.as_deref(), Some("San Francisco"));
    assert_eq!(sf.results[0].hierarchy.region.as_deref(), Some("CA"));
    assert!(sf.results[0].parcel_geometry.is_some());

    let gj = to_pelias_reverse_geojson(&sf);
    assert_eq!(gj["features"][0]["properties"]["apn"], "6272-015B");
    assert_eq!(gj["features"][0]["properties"]["locality"], "San Francisco");

    // 2. Exact Honolulu TMK parcel polygon PIP -> routed strictly to HI shard.
    let hi = engine()
        .reverse(21.31021, -157.85974, &ReverseOptions::default())
        .unwrap();
    assert_eq!(hi.routed_shards, vec!["hi"]);
    assert!(!hi.results.is_empty());
    assert_eq!(hi.results[0].match_type, "parcel");
    assert_eq!(hi.results[0].apn.as_deref(), Some("1-2-1-010:042"));

    // 3. Exact address reverse outside parcel coverage (Mountain View).
    let mv = engine()
        .reverse(37.42230, -122.08565, &ReverseOptions::default())
        .unwrap();
    assert!(!mv.results.is_empty());
    assert_eq!(mv.results[0].match_type, "address");
    assert_eq!(mv.results[0].housenumber.as_deref(), Some("1600"));
    assert_eq!(mv.results[0].hierarchy.locality.as_deref(), Some("Mountain View"));
}

#[test]
fn autocomplete_address_prefix_with_focus_and_place_prefix() {
    // 1. Address prefix + SF focus -> immediately surfaces 4865 Mission Street parcel.
    let addr_ac = engine()
        .autocomplete(
            "4865 Miss",
            &QueryOptions {
                limit: 5,
                focus_point: Some((37.75, -122.43)),
                ..QueryOptions::default()
            },
        )
        .unwrap();
    assert!(!addr_ac.results.is_empty());
    assert_eq!(addr_ac.results[0].name, "4865 Mission Street");
    assert_eq!(addr_ac.results[0].apn.as_deref(), Some("6272-015B"));

    // 2. City prefix across shards -> San Francisco #1, Honolulu #1.
    let sf_ac = engine()
        .autocomplete("San Fran", &QueryOptions { limit: 5, ..QueryOptions::default() })
        .unwrap();
    assert!(!sf_ac.results.is_empty());
    assert_eq!(sf_ac.results[0].name, "San Francisco");
    assert_eq!(sf_ac.results[0].layer, Layer::Locality);

    let hi_ac = engine()
        .autocomplete("Honol", &QueryOptions { limit: 5, ..QueryOptions::default() })
        .unwrap();
    assert!(!hi_ac.results.is_empty());
    assert_eq!(hi_ac.results[0].name, "Honolulu");
    assert_eq!(hi_ac.results[0].layer, Layer::Locality);
}

#[test]
fn phonetic_and_compound_token_rescue() {
    // Combines merged compound city (`SanFrancisco` -> `san francisco`) + Double Metaphone street
    // phonetic rescue (`Filmore` -> `Fillmore Street`) in one query!
    let r1 = query_explain("1500 Filmore St SanFrancisco 94114");
    assert!(!r1.results.is_empty());
    assert_eq!(r1.results[0].match_type, "address");
    assert_eq!(r1.results[0].name, "1500 Fillmore Street");
    assert!(haversine_meters(r1.results[0].lat, r1.results[0].lon, 37.75850, -122.43300) < 25.0);

    // Merged compound street name (`ElCamino` -> `el camino`).
    let r2 = query_explain("ElCamino Real Palo Alto");
    assert!(!r2.results.is_empty());
    assert_eq!(r2.results[0].name, "El Camino Real");
}

#[test]
fn compiled_gbdt_ranker_separates_exact_parcel_from_low_coverage_fallback() {
    let strong = RankFeatures {
        coverage_ratio: 1.0,
        uncovered_tokens: 0.0,
        avg_text_score: 1.0,
        min_text_score: 1.0,
        exact_amr_ratio: 1.0,
        num_amrs: 3.0,
        specificity: 1.0,
        popularity: 0.6,
        compactness: 0.9,
        is_parcel: 1.0,
        ..RankFeatures::default()
    };
    let weak = RankFeatures {
        coverage_ratio: 0.4,
        uncovered_tokens: 3.0,
        avg_text_score: 0.8,
        min_text_score: 0.8,
        exact_amr_ratio: 0.5,
        num_amrs: 2.0,
        specificity: 0.55,
        popularity: 0.4,
        compactness: 0.6,
        has_unmapped_hn: 1.0,
        ..RankFeatures::default()
    };
    let (strong_logit, strong_conf) = evaluate_gbdt(&strong);
    let (weak_logit, weak_conf) = evaluate_gbdt(&weak);
    assert!(
        strong_logit > weak_logit + 2.0,
        "expected strong_logit ({strong_logit}) >> weak_logit ({weak_logit})"
    );
    assert!(strong_conf >= 0.85, "expected high calibrated confidence, got {strong_conf}");
    assert!(weak_conf <= 0.45, "expected low calibrated confidence, got {weak_conf}");
}

#[test]
fn explicit_match_level_conflicting_tokens_and_ranking_profiles() {
    // 1. Exact parcel hit reports `match_level == "parcel"` and empty unmatched/conflicting tokens.
    let r_parcel = query_explain("4865 Mission St San Francisco 94112");
    assert_eq!(r_parcel.results[0].match_level, "parcel");
    assert!(r_parcel.results[0].unmatched_tokens.is_empty());
    assert!(r_parcel.results[0].conflicting_tokens.is_empty());

    // 2. Conflicting city query STILL resolves exact SF parcel AND flags `"oakland"` in `conflicting_tokens`!
    let r_conflict = query_explain("4865 Mission St 94112 Oakland");
    assert_eq!(r_conflict.results[0].match_level, "parcel");
    assert!(
        r_conflict.results[0].conflicting_tokens.contains(&"oakland".to_string()),
        "expected 'oakland' in conflicting_tokens, got {:?}",
        r_conflict.results[0].conflicting_tokens
    );

    // 3. Interpolated building-snapped address explicitly reports `interpolated_building`.
    let r_bld = query_explain("110 Elmwood Ave Palo Alto 94301");
    assert_eq!(r_bld.results[0].match_level, "interpolated_building");

    // 4. Fake street fallback explicitly reports `fallback_postalcode` + unmatched tokens.
    let r_fb = query_explain("99999 Xyzzy Fake Street 94112");
    assert_eq!(r_fb.results[0].match_level, "fallback_postalcode");
    assert!(r_fb.results[0].unmatched_tokens.contains(&"xyzzy".to_string()));

    // 5. Ranking profiles: RealEstate boosts parcel score strictly above Balanced; Delivery penalizes fallback.
    let sc_bal = engine()
        .query(
            "4865 Mission St San Francisco 94112",
            &QueryOptions {
                profile: RankingProfile::Balanced,
                ..QueryOptions::default()
            },
        )
        .unwrap()
        .results[0]
        .score;
    let sc_re = engine()
        .query(
            "4865 Mission St San Francisco 94112",
            &QueryOptions {
                profile: RankingProfile::RealEstate,
                ..QueryOptions::default()
            },
        )
        .unwrap()
        .results[0]
        .score;
    assert!(sc_re > sc_bal + 0.8, "RealEstate should boost parcel hits ({sc_re} vs {sc_bal})");

    let fb_bal = engine()
        .query(
            "99999 Xyzzy Fake Street 94112",
            &QueryOptions {
                profile: RankingProfile::Balanced,
                ..QueryOptions::default()
            },
        )
        .unwrap()
        .results[0]
        .score;
    let fb_deliv = engine()
        .query(
            "99999 Xyzzy Fake Street 94112",
            &QueryOptions {
                profile: RankingProfile::Delivery,
                ..QueryOptions::default()
            },
        )
        .unwrap()
        .results[0]
        .score;
    assert!(
        fb_deliv < fb_bal - 0.8,
        "Delivery profile should penalize broad fallback on unmapped house number ({fb_deliv} vs {fb_bal})"
    );
}

#[test]
fn structured_search_concordance_and_messy_field_recovery() {
    // Clean structured address resolves exact parcel with zero field conflicts.
    let ok_resp = engine()
        .structured(&StructuredQuery {
            housenumber: Some("4865".into()),
            street: Some("Mission Street".into()),
            locality: Some("San Francisco".into()),
            postalcode: Some("94112".into()),
            ..StructuredQuery::default()
        })
        .unwrap();
    assert!(!ok_resp.results.is_empty());
    assert_eq!(ok_resp.results[0].apn.as_deref(), Some("6272-015B"));
    assert!(ok_resp.field_conflicts.is_empty());

    // Wrong locality ("Oakland") paired with valid ZIP ("94112") STILL recovers the SF parcel
    // AND explicitly reports `field_conflicts: ["locality"]`!
    let conf_resp = engine()
        .structured(&StructuredQuery {
            housenumber: Some("4865".into()),
            street: Some("Mission St".into()),
            locality: Some("Oakland".into()),
            postalcode: Some("94112".into()),
            ..StructuredQuery::default()
        })
        .unwrap();
    assert!(!conf_resp.results.is_empty());
    assert_eq!(conf_resp.results[0].apn.as_deref(), Some("6272-015B"));
    assert!(
        conf_resp.field_conflicts.contains(&"locality".to_string()),
        "expected locality conflict, got {:?}",
        conf_resp.field_conflicts
    );
}

#[test]
fn relational_nearby_proximity_and_directional_offset() {
    // 1. Category + proximity + directional bearing filter: north of Market & Castro finds UCSF Medical Center, not St Luke (south).
    let north = engine()
        .nearby_text("hospitals within 2km north of Market St and Castro St, San Francisco", 5)
        .unwrap()
        .expect("relational query should parse");
    assert!(north.anchor.is_some());
    assert!(
        north.results.iter().any(|r| r.name == "UCSF Medical Center"),
        "expected UCSF Medical Center north of Market & Castro, got {:?}",
        north.results.iter().map(|r| &r.name).collect::<Vec<_>>()
    );
    assert!(
        !north.results.iter().any(|r| r.name == "St Luke Hospital"),
        "south hospital must be excluded by north cone"
    );

    // 2. Coffee near an exact address.
    let coffee = engine()
        .nearby_text("coffee near 4865 Mission St, San Francisco, 94112", 5)
        .unwrap()
        .expect("coffee near query should parse");
    assert!(
        coffee.results.iter().any(|r| r.name == "Mission Coffee Roasters"),
        "expected Mission Coffee Roasters near 4865 Mission St, got {:?}",
        coffee.results.iter().map(|r| &r.name).collect::<Vec<_>>()
    );

    // 3. Pure directional offset: "200m north of Market St and Castro St, San Francisco"
    let offset = engine()
        .nearby_text("200m north of Market St and Castro St, San Francisco", 5)
        .unwrap()
        .expect("directional offset query should parse");
    let anc = offset.anchor.as_ref().unwrap();
    let top = &offset.results[0];
    assert_eq!(top.match_level, "directional_offset");
    assert_eq!(top.compass, "N");
    let d = haversine_meters(anc.lat, anc.lon, top.lat, top.lon);
    assert!((d - 200.0).abs() < 5.0, "expected ~200m offset north, got {d:.1}m");
    assert!(top.lat > anc.lat, "expected north offset to increase latitude");
}

#[test]
fn pluggable_private_overlay_mounts_without_base_rebuild() {
    let dir = partitioned_fixture_dir();
    let ov_csv = dir.join("private_depots.csv");
    std::fs::write(
        &ov_csv,
        "id,name,lat,lon,layer,aliases,locality,postcode\n\
         dep42,Acme Fulfillment Hub 42,37.7210,-122.4370,campus,Depot 42|SF Logistics Hub,San Francisco,94112\n",
    )
    .unwrap();
    let entities = texspace_ingest::overlay::read_overlay_table(&ov_csv).unwrap();
    let ov_db = dir.join("private_depots.db");
    IndexBuilder::new(BuildConfig::default())
        .build(&ov_db, entities, Vec::new(), Vec::new())
        .unwrap();

    // Mount private overlay dynamically on top of untouched base router!
    let eng = TexspaceEngine::open_with_overlays(dir, &[ov_db]).unwrap();
    assert_eq!(eng.overlays().len(), 1);
    assert_eq!(eng.metadata().overlays.len(), 1);

    // 1. Forward search by primary name & alias
    let r1 = eng
        .query("Acme Fulfillment Hub 42", &QueryOptions::default())
        .unwrap();
    assert!(!r1.results.is_empty());
    assert_eq!(r1.results[0].name, "Acme Fulfillment Hub 42");
    assert!(r1.results[0].source_id.starts_with("overlay:private_depots:"));

    let r_alias = eng.query("Depot 42 94112", &QueryOptions::default()).unwrap();
    assert!(!r_alias.results.is_empty());
    assert_eq!(r_alias.results[0].name, "Acme Fulfillment Hub 42");

    // 2. Autocomplete finds private overlay site
    let ac = eng.autocomplete("Acme Ful", &QueryOptions::default()).unwrap();
    assert!(ac.results.iter().any(|r| r.name == "Acme Fulfillment Hub 42"));

    // 3. Reverse geocoding at overlay coordinate returns it
    let rev = eng
        .reverse(37.7210, -122.4370, &ReverseOptions::default())
        .unwrap();
    assert!(rev.results.iter().any(|r| r.name == "Acme Fulfillment Hub 42"));

    // 4. Relational nearby search discovers private overlay warehouse near 4865 Mission St!
    let nb = eng
        .nearby_text("warehouses near 4865 Mission St, San Francisco, 94112", 5)
        .unwrap()
        .unwrap();
    assert!(
        nb.results.iter().any(|r| r.name == "Acme Fulfillment Hub 42"),
        "expected overlay warehouse in nearby results, got {:?}",
        nb.results.iter().map(|r| &r.name).collect::<Vec<_>>()
    );
}

#[test]
fn hawaii_hyphenated_zone_housenumber_resolves_exact_rooftop() {
    let resp = query_explain("98-1234 Kaahumanu St Honolulu HI");
    assert!(!resp.results.is_empty());
    assert_eq!(resp.results[0].match_level, "rooftop");
    assert_eq!(resp.results[0].housenumber.as_deref(), Some("981234"));
    assert!(haversine_meters(resp.results[0].lat, resp.results[0].lon, 21.39012, -157.95012) < 15.0);
}

#[test]
fn compact_agent_json_and_metadata_surface() {
    let resp = query_explain("4865 Mission St San Francisco 94112");
    let compact = to_compact_search_json(&resp);
    assert_eq!(compact["count"], 1);
    assert_eq!(compact["results"][0]["match_level"], "parcel");
    assert_eq!(compact["results"][0]["apn"], "6272-015B");
    assert!(compact["results"][0].get("unmatched_tokens").is_none());

    let meta = engine().metadata();
    assert_eq!(meta.mode, "partitioned");
    assert_eq!(meta.router_schema_version.as_deref(), Some("3"));
    assert_eq!(meta.shards.len(), 2);
}

#[test]
fn global_multilingual_router_v3_prominence_typos_cjk_europe_and_plus_codes() {
    let dir = std::env::temp_dir().join(format!("texspace3_global_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let fr_dir = dir.join("shards/fr_idf");
    let tx_dir = dir.join("shards/us_tx");
    let de_dir = dir.join("shards/de_be");
    let gb_dir = dir.join("shards/gb_lon");
    let jp_dir = dir.join("shards/jp_kanto");
    for d in [&fr_dir, &tx_dir, &de_dir, &gb_dir, &jp_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    // 1. Paris, France (high popularity) vs Paris, Texas (lower popularity) -> tests Router v3 top_shards prominence!
    let fr_core = fr_dir.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &fr_core,
            vec![
                wof_poly(1001, Layer::Country, "France", "FR", &[], 46.2, 2.2, 0.92, vec![], (41.0, -5.0, 51.5, 9.5)),
                wof_poly(1002, Layer::Locality, "Paris", "", &[], 48.8566, 2.3522, 0.96, vec![1001], (48.81, 2.22, 48.91, 2.47)),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let tx_core = tx_dir.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &tx_core,
            vec![
                wof_poly(2001, Layer::Region, "Texas", "TX", &[], 31.0, -100.0, 0.85, vec![], (25.8, -106.7, 36.5, -93.5)),
                wof_poly(2002, Layer::Locality, "Paris", "", &[], 33.6609, -95.5555, 0.35, vec![2001], (33.60, -95.62, 33.72, -95.48)),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    // 2. Germany (Berlin + Friedrichstraße trailing house number + compound decompounding)
    let de_core = de_dir.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &de_core,
            vec![
                wof_poly(3001, Layer::Country, "Germany", "DE", &["Deutschland"], 51.1, 10.4, 0.92, vec![], (47.2, 5.8, 55.1, 15.1)),
                wof_poly(3002, Layer::Locality, "Berlin", "", &[], 52.5200, 13.4050, 0.94, vec![3001], (52.34, 13.09, 52.68, 13.76)),
                wof_poly(3003, Layer::PostalCode, "10117", "", &[], 52.5170, 13.3889, 0.45, vec![3002], (52.50, 13.36, 52.53, 13.41)),
                street_entity("de:friedrich", "Friedrichstraße", &["friedrich str"], &[(52.5060, 13.3895), (52.5260, 13.3885)]),
            ],
            vec![RawAddress {
                street_norm: "friedrichstrasse".into(),
                street_display: "Friedrichstraße".into(),
                housenumber: "43".into(),
                lat: 52.5125,
                lon: 13.3892,
                postcode: "10117".into(),
                city: "Berlin".into(),
            }],
            vec![],
        )
        .unwrap();

    // 3. UK (London + SW1A 2AA + Downing Street)
    let gb_core = gb_dir.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &gb_core,
            vec![
                wof_poly(4001, Layer::Country, "United Kingdom", "GB", &["UK"], 55.3, -3.4, 0.92, vec![], (49.8, -8.2, 60.9, 1.8)),
                wof_poly(4002, Layer::Locality, "London", "", &[], 51.5074, -0.1278, 0.97, vec![4001], (51.28, -0.51, 51.70, 0.33)),
                wof_poly(4003, Layer::PostalCode, "SW1A 2AA", "", &["sw1a2aa", "sw1a"], 51.5034, -0.1276, 0.45, vec![4002], (51.500, -0.132, 51.507, -0.122)),
                street_entity("gb:downing", "Downing Street", &[], &[(51.5032, -0.1282), (51.5035, -0.1268)]),
            ],
            vec![RawAddress {
                street_norm: "downing st".into(),
                street_display: "Downing Street".into(),
                housenumber: "10".into(),
                lat: 51.50336,
                lon: -0.12762,
                postcode: "SW1A 2AA".into(),
                city: "London".into(),
            }],
            vec![],
        )
        .unwrap();

    // 4. Japan (dual-script Tokyo + Shibuya + Dogenzaka + Tokyo Station)
    let jp_core = jp_dir.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &jp_core,
            vec![
                wof_poly(5001, Layer::Region, "東京都", "JP-13", &["Tokyo"], 35.6762, 139.6503, 0.96, vec![], (35.50, 139.20, 35.90, 139.95)),
                wof_poly(5002, Layer::Locality, "渋谷区", "", &["Shibuya"], 35.6595, 139.7004, 0.80, vec![5001], (35.64, 139.66, 35.69, 139.72)),
                landmark_point("jp:dogen", "道玄坂", &["Dogenzaka"], 35.6585, 139.6975),
                landmark_point("jp:tokyo_st", "東京駅", &["Tokyo Station"], 35.6812, 139.7671),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let router_path = dir.join("router.db");
    let report = build_router_db(
        &[
            ShardInput { name: "fr_idf".into(), core_path: fr_core, parcels_path: None },
            ShardInput { name: "us_tx".into(), core_path: tx_core, parcels_path: None },
            ShardInput { name: "de_be".into(), core_path: de_core, parcels_path: None },
            ShardInput { name: "gb_lon".into(), core_path: gb_core, parcels_path: None },
            ShardInput { name: "jp_kanto".into(), core_path: jp_core, parcels_path: None },
        ],
        &router_path,
    )
    .unwrap();
    assert!(report.admin_places >= 8);
    assert!(report.admin_trigrams > 0);

    let g = TexspaceEngine::open(&dir).unwrap();

    // A. Prominence routing: bare "Paris" returns Paris, France (not Paris, TX)
    let r_paris = g.query("Paris", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(r_paris.results[0].lat, r_paris.results[0].lon, 48.8566, 2.3522) < 500.0);

    // B. Trailing European house number + German compound street ("Friedrichstraße 43" AND "Friedrich Str 43")
    let r_de1 = g.query("Friedrichstraße 43, 10117 Berlin", &QueryOptions::default()).unwrap();
    assert_eq!(r_de1.results[0].match_level, "rooftop");
    assert_eq!(r_de1.results[0].housenumber.as_deref(), Some("43"));
    let r_de2 = g.query("Friedrich Str 43 Berlin", &QueryOptions::default()).unwrap();
    assert_eq!(r_de2.results[0].match_level, "rooftop");

    // C. UK address with alphanumeric postcode AND misspelled city routed via global admin trigrams!
    let r_uk = g.query("10 Downing Street SW1A 2AA Londn", &QueryOptions::default()).unwrap();
    assert_eq!(r_uk.results[0].match_level, "rooftop");
    assert!(haversine_meters(r_uk.results[0].lat, r_uk.results[0].lon, 51.50336, -0.12762) < 30.0);

    // D. Japanese unspaced Kanji AND English/Romanized dual-script lookup!
    let r_jp_kanji = g.query("東京都渋谷区道玄坂", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(r_jp_kanji.results[0].lat, r_jp_kanji.results[0].lon, 35.6585, 139.6975) < 50.0);
    let r_jp_en = g.query("Dogenzaka Shibuya Tokyo", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(r_jp_en.results[0].lat, r_jp_en.results[0].lon, 35.6585, 139.6975) < 50.0);

    // E. 100%-typo query routed via embedded Router v3 global admin trigrams ("Berlnn" -> Berlin!)
    let r_typo = g.query("Berlnn", &QueryOptions { explain: true, ..QueryOptions::default() }).unwrap();
    assert_eq!(r_typo.results[0].name, "Berlin");
    assert!(r_typo.explain.unwrap().routed_shards.contains(&"de_be".to_string()));

    // F. Direct Plus Code ("8Q7XMQJ9+X7" -> Tokyo Station!) & WGS84 coordinates
    let r_olc = g.query("8Q7XMQJ9+X7", &QueryOptions::default()).unwrap();
    assert_eq!(r_olc.results[0].match_level, "plus_code");
    assert!(haversine_meters(r_olc.results[0].lat, r_olc.results[0].lon, 35.6812, 139.7671) < 500.0);

    let r_coord = g.query("51.50336, -0.12762", &QueryOptions::default()).unwrap();
    assert_eq!(r_coord.results[0].match_level, "coordinate");
    assert!(r_coord.results[0].label.contains("Downing Street"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sub_premise_units_po_box_and_condo_parcel_stack_determinism() {
    let dir = std::env::temp_dir().join(format!(
        "texspace_sub_premise_condo_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("core.db");

    // Create a 3-unit condo stack sharing exact situs `100 Mission St` (different parcel IDs & slight offsets)
    let make_condo = |apn: &str, lat: f64, lon: f64| RawParcel {
        apn_norm: apn.replace('-', ""),
        apn_display: apn.to_string(),
        street_norm: Some("mission st".to_string()),
        street_display: Some("Mission Street".to_string()),
        from_number: Some("100".to_string()),
        to_number: Some("100".to_string()),
        lat,
        lon,
        postcode: "94112".to_string(),
        geometry: rect_poly(lat - 0.0001, lon - 0.0001, lat + 0.0001, lon + 0.0001),
    };
    let make_addr = |st: &str, hn: &str, lat: f64, lon: f64, pc: &str| RawAddress {
        street_norm: normalize_attribute(st),
        street_display: st.to_string(),
        housenumber: hn.to_string(),
        lat,
        lon,
        postcode: pc.to_string(),
        city: "San Francisco".to_string(),
    };

    IndexBuilder::new(BuildConfig::default())
        .build(
            &db,
            vec![
                wof_poly(
                    85922583,
                    Layer::Locality,
                    "San Francisco",
                    "",
                    &["SF"],
                    37.76,
                    -122.44,
                    0.85,
                    vec![],
                    (37.70, -122.52, 37.82, -122.36),
                ),
                wof_poly(
                    94112,
                    Layer::PostalCode,
                    "94112",
                    "",
                    &[],
                    37.72,
                    -122.44,
                    0.50,
                    vec![85922583],
                    (37.705, -122.465, 37.740, -122.415),
                ),
                street_entity(
                    "osm:mission_condo",
                    "Mission Street",
                    &["Mission St"],
                    &[(37.7180, -122.4400), (37.7230, -122.4350)],
                ),
            ],
            vec![
                make_addr("Mission St", "4865", 37.72047, -122.43765, "94112"),
                make_addr("Mission St", "100", 37.71900, -122.43900, "94112"),
            ],
            vec![
                // Outlier offset unit + two tight central units — deterministic stack selector picks central unit!
                make_condo("7261-010", 37.71950, -122.43850),
                make_condo("7261-011", 37.71900, -122.43900),
                make_condo("7261-012", 37.71902, -122.43898),
            ],
        )
        .unwrap();

    let engine = TexspaceEngine::open(&db).unwrap();

    // 1. Standard Apt/Suite/Floor/# unit extraction (returned cleanly, zero unmatched noise!)
    let r_apt = engine
        .query("4865 Mission St Apt 4B, San Francisco, CA 94112", &QueryOptions::default())
        .unwrap();
    assert_eq!(r_apt.results[0].housenumber.as_deref(), Some("4865"));
    assert_eq!(r_apt.results[0].unit.as_deref(), Some("Apt 4B"));
    assert!(r_apt.results[0].unmatched_tokens.is_empty());

    let r_hash = engine
        .query("4865 Mission St #2B, San Francisco, CA 94112", &QueryOptions::default())
        .unwrap();
    assert_eq!(r_hash.results[0].housenumber.as_deref(), Some("4865"));
    assert_eq!(r_hash.results[0].unit.as_deref(), Some("Unit 2B"));

    let r_floor = engine
        .query("4865 Mission St 3rd Floor, San Francisco, CA 94112", &QueryOptions::default())
        .unwrap();
    assert_eq!(r_floor.results[0].unit.as_deref(), Some("Floor 3"));

    // 2. PO Box resolves cleanly to enclosing ZIP with explicit `match_level = "po_box"`
    //    and NEVER falsely interpolates `"1234"` onto Mission Street!
    let r_pob = engine
        .query("P.O. Box 1234, San Francisco, CA 94112", &QueryOptions::default())
        .unwrap();
    assert_eq!(r_pob.results[0].match_level, "po_box");
    assert_eq!(r_pob.results[0].unit.as_deref(), Some("PO Box 1234"));
    assert!(r_pob.results[0].housenumber.is_none());

    // 3. Multi-unit condo stack returns deterministic central parcel (not arbitrary first row `7261-010`)
    let r_condo = engine
        .query("100 Mission St Suite 300, San Francisco, CA 94112", &QueryOptions::default())
        .unwrap();
    assert_eq!(r_condo.results[0].match_level, "parcel");
    assert_eq!(r_condo.results[0].unit.as_deref(), Some("Suite 300"));
    assert_eq!(r_condo.results[0].apn.as_deref(), Some("7261-012"));

    // 4. Structured search canonicalizes explicit `unit` field
    let r_struct = engine
        .structured(&StructuredQuery {
            housenumber: Some("4865".into()),
            street: Some("Mission St".into()),
            unit: Some("ste 210".into()),
            locality: Some("San Francisco".into()),
            postalcode: Some("94112".into()),
            ..StructuredQuery::default()
        })
        .unwrap();
    assert_eq!(r_struct.results[0].unit.as_deref(), Some("Suite 210"));

    // 5. Compact agent JSON exposes `unit` cleanly
    let compact = to_compact_search_json(&r_apt);
    assert_eq!(compact["results"][0]["unit"], "Apt 4B");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn iata_airport_prominence_and_locality_anchor_over_subneighbourhood() {
    let dir = std::env::temp_dir().join("texspace_reg_iata_anchor");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("core.db");

    IndexBuilder::new(BuildConfig::default())
        .build(
            &db,
            vec![
                // Major commercial airport with IATA code `sfo`
                RawEntity {
                    source: Source::Geonames,
                    layer: Layer::Landmark,
                    source_id: "gn:5391989".into(),
                    name: "San Francisco International Airport".into(),
                    shortcode: "SFO".into(),
                    lat: 37.6188,
                    lon: -122.3758,
                    popularity: 0.90,
                    attributes: vec![
                        "san francisco international airport".into(),
                        "sfo".into(),
                    ],
                    parents: vec![],
                    geometry: Geometry::Point(Point::new(-122.3758, 37.6188)),
                    point_radius_m: 1200.0,
                },
                // Obscure lower-popularity 3-letter region sharing code `sfo`
                wof_poly(
                    99001,
                    Layer::Region,
                    "San Fernando",
                    "SFO",
                    &["SFO"],
                    10.2802,
                    -61.4541,
                    0.55,
                    vec![],
                    (10.23, -61.50, 10.33, -61.40),
                ),
                // Metropolis + prominent ward Locality vs distant homonym Locality+Neighbourhood pair
                wof_poly(
                    99002,
                    Layer::Locality,
                    "東京都",
                    "",
                    &["Tokyo"],
                    35.6769,
                    139.7639,
                    0.95,
                    vec![],
                    (35.30, 139.35, 35.95, 140.05),
                ),
                wof_poly(
                    99003,
                    Layer::Locality,
                    "新宿区",
                    "",
                    &["Shinjuku"],
                    35.6938,
                    139.7036,
                    0.64,
                    vec![99002],
                    (35.67, 139.67, 35.72, 139.74),
                ),
                wof_poly(
                    99004,
                    Layer::Locality,
                    "新宿",
                    "",
                    &["Shinjuku"],
                    35.3869,
                    139.9192,
                    0.55,
                    vec![99002],
                    (35.37, 139.90, 35.40, 139.94),
                ),
                wof_poly(
                    99005,
                    Layer::Neighbourhood,
                    "新宿",
                    "",
                    &["Shinjuku"],
                    35.3869,
                    139.9192,
                    0.36,
                    vec![99004],
                    (35.38, 139.91, 35.39, 139.93),
                ),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let engine = TexspaceEngine::open(&db).unwrap();

    // 1. IATA airport code `SFO` resolves to San Francisco International Airport over obscure region
    let r_sfo = engine.query("SFO", &QueryOptions::default()).unwrap();
    assert!(!r_sfo.results.is_empty());
    assert_eq!(r_sfo.results[0].name, "San Francisco International Airport");

    // 2. `Shinjuku, Tokyo` resolves to prominent Shinjuku-ku (35.6938, 139.7036), NOT Chiba homonym
    let r_shj = engine
        .query("Shinjuku, Tokyo", &QueryOptions::default())
        .unwrap();
    assert!(!r_shj.results.is_empty());
    assert_eq!(r_shj.results[0].name, "新宿区");
    assert!((r_shj.results[0].lat - 35.6938).abs() < 0.01);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn australian_suburb_macrohood_polygon_and_rooftop_postcode_reverse() {
    let dir = std::env::temp_dir().join(format!("texspace_au_suburb_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("au_nsw.db");

    // Simulate NSW Central Coast: enclosing Region polygon (`New South Wales`), enclosing Macrohood
    // suburb polygon (`Hamlyn Terrace`), a distant point-only GeoNames Locality (`Wyong`), and a
    // nearby point-only neighbor PostalCode (`2263`) vs the rooftop's authoritative G-NAF postcode (`2259`).
    let wyong_point = RawEntity {
        source: Source::Geonames,
        layer: Layer::Locality,
        source_id: "gn:wyong".into(),
        name: "Wyong".into(),
        shortcode: String::new(),
        lat: -33.2810,
        lon: 151.4250,
        popularity: 0.70,
        attributes: vec![normalize_attribute("Wyong")],
        parents: vec![],
        geometry: Geometry::Point(Point::new(151.4250, -33.2810)),
        point_radius_m: 1000.0,
    };
    let pc_2263_point = RawEntity {
        source: Source::Overture,
        layer: Layer::PostalCode,
        source_id: "ov:2263".into(),
        name: "2263".into(),
        shortcode: String::new(),
        lat: -33.2550,
        lon: 151.4860,
        popularity: 0.40,
        attributes: vec!["2263".into()],
        parents: vec![],
        geometry: Geometry::Point(Point::new(151.4860, -33.2550)),
        point_radius_m: 1000.0,
    };

    IndexBuilder::new(BuildConfig::default())
        .build(
            &db,
            vec![
                wof_poly(
                    81001,
                    Layer::Region,
                    "New South Wales",
                    "NSW",
                    &["NSW"],
                    -33.30,
                    151.40,
                    0.92,
                    vec![],
                    (-34.0, 150.5, -32.5, 152.0),
                ),
                wof_poly(
                    81002,
                    Layer::Macrohood,
                    "Hamlyn Terrace",
                    "",
                    &[],
                    -33.2525,
                    151.4840,
                    0.45,
                    vec![],
                    (-33.260, 151.475, -33.245, 151.495),
                ),
                wyong_point,
                pc_2263_point,
                street_entity(
                    "au:hamlyn",
                    "Hamlyn Road",
                    &[],
                    &[(-33.2515, 151.4820), (-33.2535, 151.4860)],
                ),
            ],
            vec![RawAddress {
                street_norm: "hamlyn rd".into(),
                street_display: "Hamlyn Road".into(),
                housenumber: "16".into(),
                lat: -33.25232,
                lon: 151.48382,
                postcode: "2259".into(),
                city: "Hamlyn Terrace".into(),
            }],
            vec![],
        )
        .unwrap();

    let engine = TexspaceEngine::open(&db).unwrap();

    // Reverse at 16 Hamlyn Road must use the exact enclosing Macrohood (`Hamlyn Terrace`) rather than
    // the distant point-only `Wyong` Locality AND must prefer the exact rooftop postcode `2259` over `2263`.
    let rev = engine
        .reverse(-33.25232, 151.48382, &ReverseOptions::default())
        .unwrap();
    assert!(!rev.results.is_empty());
    let top = &rev.results[0];
    assert_eq!(top.name, "16 Hamlyn Road");
    assert_eq!(top.hierarchy.locality.as_deref(), Some("Hamlyn Terrace"));
    assert_eq!(top.hierarchy.region.as_deref(), Some("New South Wales"));
    assert_eq!(top.hierarchy.postalcode.as_deref(), Some("2259"));
    assert!(
        top.label.contains("Hamlyn Terrace") && top.label.contains("2259") && !top.label.contains("Wyong"),
        "unexpected reverse label: {}",
        top.label
    );

    // Forward geocoding must also include Macrohood suburb in the context label.
    let fwd = engine
        .query("16 Hamlyn Road, Hamlyn Terrace, NSW", &QueryOptions::default())
        .unwrap();
    assert!(!fwd.results.is_empty());
    assert_eq!(fwd.results[0].match_level, "rooftop");
    assert!(
        fwd.results[0].label.contains("Hamlyn Terrace"),
        "expected Macrohood in forward label, got {}",
        fwd.results[0].label
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multiline_international_vcf_addresses_baltic_ranges_and_prefixes() {
    let dir = std::env::temp_dir().join(format!("texspace_intl_vcf_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("intl.db");

    IndexBuilder::new(BuildConfig::default())
        .build(
            &db,
            vec![
                // Lithuania: `Šilo g.` + `Vilniaus rajono savivaldybė` + `LT-14028` postcode prefix
                wof_poly(
                    82001,
                    Layer::Country,
                    "Lithuania",
                    "LT",
                    &[],
                    55.17,
                    23.88,
                    0.85,
                    vec![],
                    (53.8, 20.9, 56.5, 26.9),
                ),
                wof_poly(
                    82002,
                    Layer::County,
                    "Vilniaus rajono savivaldybė",
                    "",
                    &[],
                    54.80,
                    25.25,
                    0.65,
                    vec![],
                    (54.55, 25.00, 54.95, 25.70),
                ),
                street_entity(
                    "lt:silo",
                    "Šilo g.",
                    &[],
                    &[(54.8040, 25.2370), (54.8055, 25.2395)],
                ),
                // Italy: `Via Neri di Bicci` with range `12–16` + `Latium Region`
                wof_poly(
                    82010,
                    Layer::Country,
                    "Italy",
                    "IT",
                    &[],
                    42.5,
                    12.5,
                    0.90,
                    vec![],
                    (36.6, 6.6, 47.1, 18.6),
                ),
                wof_poly(
                    82011,
                    Layer::Region,
                    "Lazio",
                    "",
                    &["Latium"],
                    41.9,
                    12.5,
                    0.80,
                    vec![],
                    (41.2, 11.4, 42.9, 14.0),
                ),
                wof_poly(
                    82012,
                    Layer::Locality,
                    "Roma",
                    "",
                    &["Rome"],
                    41.95,
                    12.48,
                    0.94,
                    vec![],
                    (41.75, 12.25, 42.10, 12.75),
                ),
                street_entity(
                    "it:bicci",
                    "Via Neri di Bicci",
                    &[],
                    &[(41.9990, 12.4880), (42.0000, 12.4892)],
                ),
                // Taiwan: `No. 397, YánPíng Rd`
                wof_poly(
                    82020,
                    Layer::Country,
                    "Taiwan",
                    "TW",
                    &[],
                    23.7,
                    121.0,
                    0.88,
                    vec![],
                    (21.9, 120.0, 25.3, 122.0),
                ),
                wof_poly(
                    82021,
                    Layer::Locality,
                    "中壢區",
                    "",
                    &["Zhongli"],
                    24.96,
                    121.22,
                    0.72,
                    vec![],
                    (24.90, 121.15, 25.02, 121.28),
                ),
                street_entity(
                    "tw:yanping",
                    "延平路",
                    &["Yanping Rd"],
                    &[(24.9580, 121.2250), (24.9620, 121.2290)],
                ),
            ],
            vec![
                RawAddress {
                    street_norm: "silo g".into(),
                    street_display: "Šilo g.".into(),
                    housenumber: "4".into(),
                    lat: 54.80477,
                    lon: 25.23816,
                    postcode: "LT-14028".into(),
                    city: "Didžioji Riešė".into(),
                },
                RawAddress {
                    street_norm: "via neri di bicci".into(),
                    street_display: "Via Neri di Bicci".into(),
                    housenumber: "12".into(),
                    lat: 41.99950,
                    lon: 12.48860,
                    postcode: "00188".into(),
                    city: "Roma".into(),
                },
                RawAddress {
                    street_norm: "yanping rd".into(),
                    street_display: "延平路".into(),
                    housenumber: "397".into(),
                    lat: 24.96007,
                    lon: 121.22701,
                    postcode: "320".into(),
                    city: "中壢區".into(),
                },
            ],
            vec![],
        )
        .unwrap();

    let engine = TexspaceEngine::open(&db).unwrap();

    // 1. Multiline Lithuanian address: `Šilo gatvė` -> `Šilo g.`, `Vilniaus rajonas` -> `Vilniaus rajono savivaldybė`, `LT-14028` matches `14028`
    let r_lt = engine
        .query("4 Šilo gatvė\n14028 Vilniaus rajonas\nLithuania", &QueryOptions::default())
        .unwrap();
    assert!(!r_lt.results.is_empty());
    assert_eq!(r_lt.results[0].match_level, "rooftop");
    assert_eq!(r_lt.results[0].name, "4 Šilo g.");
    assert!(
        r_lt.results[0].label.contains("Vilniaus rajono savivaldybė"),
        "expected county fallback in label, got {}",
        r_lt.results[0].label
    );

    // 2. Multiline Italian address with en-dash house range `12–16` & `Latium Region`
    let r_it = engine
        .query("12–16 Via Neri di Bicci\n00188 Rome Latium Region\nItaly", &QueryOptions::default())
        .unwrap();
    assert!(!r_it.results.is_empty());
    assert_eq!(r_it.results[0].match_level, "rooftop");
    assert_eq!(r_it.results[0].name, "12-16 Via Neri di Bicci");
    assert!(
        !r_it.results[0].conflicting_tokens.iter().any(|t| t == "region"),
        "trailing `region` qualifier should not conflict: {:?}",
        r_it.results[0].conflicting_tokens
    );

    // 3. Multiline Taiwanese address with `No. 397, YánPíng Rd`
    let r_tw = engine
        .query("Taiwan\n320 Zhongli\nNo. 397, YánPíng Rd", &QueryOptions::default())
        .unwrap();
    assert!(!r_tw.results.is_empty());
    assert_eq!(r_tw.results[0].match_level, "rooftop");
    assert_eq!(r_tw.results[0].housenumber.as_deref(), Some("397"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn city_prominence_vs_same_name_poi_and_global_reverse_hierarchy() {
    let dir = std::env::temp_dir().join(format!("texspace_city_rev_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let shard_home = dir.join("shards/home");
    let shard_border = dir.join("shards/a_border");
    std::fs::create_dir_all(&shard_home).unwrap();
    std::fs::create_dir_all(&shard_border).unwrap();

    // 1. Border shard (alphabetically first) contains only a duplicate POI with no country/region,
    //    while home shard contains the full Country/Region/Locality/Macrohood polygons + Manchester UK city
    //    alongside a same-name GeoNames Landmark.
    let border_db = shard_border.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &border_db,
            vec![RawEntity {
                source: Source::Overture,
                layer: Layer::Venue,
                source_id: "ov:coffee1".into(),
                name: "Corner Coffee".into(),
                shortcode: String::new(),
                lat: 51.5136,
                lon: -0.1365,
                popularity: 0.40,
                attributes: vec![normalize_attribute("Corner Coffee")],
                parents: vec![],
                geometry: Geometry::Point(Point::new(-0.1365, 51.5136)),
                point_radius_m: 100.0,
            }],
            vec![],
            vec![],
        )
        .unwrap();

    let home_db = shard_home.join("core.db");
    let manchester_city = RawEntity {
        source: Source::Overture,
        layer: Layer::Locality,
        source_id: "ov:manchester_uk".into(),
        name: "Manchester".into(),
        shortcode: String::new(),
        lat: 53.4795,
        lon: -2.2451,
        popularity: 0.83,
        attributes: vec!["manchester".into()],
        parents: vec![],
        geometry: Geometry::Point(Point::new(-2.2451, 53.4795)),
        point_radius_m: 1000.0,
    };
    let manchester_gn_poi = RawEntity {
        source: Source::Geonames,
        layer: Layer::Landmark,
        source_id: "gn:manchester_poi".into(),
        name: "Manchester".into(),
        shortcode: String::new(),
        lat: 53.4869,
        lon: -2.2654,
        popularity: 0.72,
        attributes: vec!["manchester".into()],
        parents: vec![],
        geometry: Geometry::Point(Point::new(-2.2654, 53.4869)),
        point_radius_m: 500.0,
    };
    let london_pt = RawEntity {
        source: Source::Geonames,
        layer: Layer::Locality,
        source_id: "gn:london".into(),
        name: "London".into(),
        shortcode: String::new(),
        lat: 51.5074,
        lon: -0.1278,
        popularity: 0.97,
        attributes: vec!["london".into()],
        parents: vec![],
        geometry: Geometry::Point(Point::new(-0.1278, 51.5074)),
        point_radius_m: 2000.0,
    };
    let coffee_home = RawEntity {
        source: Source::Overture,
        layer: Layer::Venue,
        source_id: "ov:coffee1".into(),
        name: "Corner Coffee".into(),
        shortcode: String::new(),
        lat: 51.5136,
        lon: -0.1365,
        popularity: 0.40,
        attributes: vec![normalize_attribute("Corner Coffee")],
        parents: vec![],
        geometry: Geometry::Point(Point::new(-0.1365, 51.5136)),
        point_radius_m: 100.0,
    };
    IndexBuilder::new(BuildConfig::default())
        .build(
            &home_db,
            vec![
                // Wide Country & Region polygons (centroid > 8 deg away tests full-shard PIP)
                wof_poly(
                    83001,
                    Layer::Country,
                    "United Kingdom",
                    "GB",
                    &[],
                    55.5,
                    -3.5,
                    0.95,
                    vec![],
                    (49.5, -8.5, 61.0, 2.0),
                ),
                wof_poly(
                    83002,
                    Layer::Region,
                    "England",
                    "",
                    &[],
                    53.0,
                    -1.5,
                    0.90,
                    vec![],
                    (49.8, -6.5, 56.0, 2.0),
                ),
                wof_poly(
                    83003,
                    Layer::Macrohood,
                    "Soho",
                    "",
                    &[],
                    51.5140,
                    -0.1355,
                    0.45,
                    vec![],
                    (51.510, -0.140, 51.517, -0.130),
                ),
                london_pt,
                coffee_home,
                manchester_city,
                manchester_gn_poi,
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let router_path = dir.join("router.db");
    build_router_db(
        &[
            ShardInput { name: "a_border".into(), core_path: border_db, parcels_path: None },
            ShardInput { name: "home".into(), core_path: home_db, parcels_path: None },
        ],
        &router_path,
    )
    .unwrap();

    let engine = TexspaceEngine::open(&dir).unwrap();

    // 1. `"Manchester"` must select the canonical Overture Locality (`53.4795`), not the GeoNames POI (`53.4869`).
    let fwd = engine.query("Manchester", &QueryOptions::default()).unwrap();
    assert!(!fwd.results.is_empty());
    assert_eq!(fwd.results[0].layer, Layer::Locality);
    assert!((fwd.results[0].lat - 53.4795).abs() < 0.001);

    // 2. Multi-shard reverse at Soho must pick the home shard's rich hierarchy (`Soho, London, England`,
    //    `country = United Kingdom`) over `a_border`'s stripped duplicate, AND keep `London` alongside `Soho`!
    let rev = engine
        .reverse(51.5136, -0.1365, &ReverseOptions { limit: 3, ..ReverseOptions::default() })
        .unwrap();
    assert!(!rev.results.is_empty());
    let top = &rev.results[0];
    assert_eq!(top.name, "Corner Coffee");
    assert_eq!(top.hierarchy.macrohood.as_deref(), Some("Soho"));
    assert_eq!(top.hierarchy.locality.as_deref(), Some("London"));
    assert_eq!(top.hierarchy.region.as_deref(), Some("England"));
    assert_eq!(top.hierarchy.country.as_deref(), Some("United Kingdom"));
    assert!(
        top.label.contains("Soho") && top.label.contains("London"),
        "expected both Soho and London in label, got {}",
        top.label
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn global_hardening_addresses_highways_transit_and_european_forms() {
    let dir = std::env::temp_dir().join(format!(
        "texspace_global_hardening_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("core.db");

    let entities = vec![
        // 1. Queens NY + Melbourne AU + Vancouver CA + Austin TX + London UK + Madrid ES + Clermont-Ferrand FR
        wof_poly(90001, Layer::Locality, "Queens", "", &["New York"], 40.775, -73.910, 0.85, vec![], (40.70, -73.97, 40.82, -73.75)),
        wof_poly(90002, Layer::PostalCode, "11105", "", &[], 40.777, -73.908, 0.50, vec![], (40.76, -73.92, 40.79, -73.89)),
        street_entity("osm:ditmars", "Ditmars Boulevard", &[], &[(40.774, -73.915), (40.778, -73.905)]),

        wof_poly(90003, Layer::Locality, "Carlton", "", &["Melbourne"], -37.800, 144.967, 0.70, vec![], (-37.82, 144.95, -37.78, 144.99)),
        street_entity("osm:lygon", "Lygon Street", &[], &[(-37.805, 144.966), (-37.795, 144.968)]),

        wof_poly(90004, Layer::Locality, "Vancouver", "", &[], 49.264, -123.155, 0.85, vec![], (49.20, -123.25, 49.30, -123.02)),
        street_entity("osm:broadway_w", "Broadway W", &[], &[(49.263, -123.160), (49.264, -123.150)]),

        wof_poly(90005, Layer::Locality, "Austin", "", &[], 30.267, -97.743, 0.85, vec![], (30.15, -97.95, 30.45, -97.60)),
        wof_poly(90006, Layer::Region, "Texas", "TX", &[], 31.0, -99.0, 0.90, vec![], (25.8, -106.6, 36.5, -93.5)),
        street_entity("osm:sh71", "West State Highway 71", &[], &[(30.235, -97.865), (30.236, -97.855)]),
        street_entity("osm:fm620", "North Farm to Market 620", &[], &[(30.440, -97.810), (30.445, -97.800)]),
        street_entity("osm:slamar", "South Lamar Boulevard", &[], &[(30.230, -97.790), (30.240, -97.780)]),

        wof_poly(90007, Layer::Locality, "London", "", &[], 51.507, -0.128, 0.95, vec![], (51.35, -0.45, 51.65, 0.15)),
        wof_poly(90008, Layer::Country, "United Kingdom", "UK", &["GB"], 54.0, -2.0, 0.95, vec![], (49.5, -8.5, 61.0, 2.0)),
        landmark_point("ov:hammersmith_tube", "Hammersmith London Underground Station", &[], 51.4936, -0.2251),
        landmark_point("ov:perivale_stn", "Perivale Station", &[], 51.5366, -0.3232),
        landmark_point("ov:colindale_tube", "Colindale Underground Station", &[], 51.5955, -0.2500),

        wof_poly(90009, Layer::Locality, "Madrid", "", &[], 40.416, -3.703, 0.90, vec![], (40.30, -3.85, 40.55, -3.55)),
        street_entity("osm:gavia", "Avenida Gavia", &[], &[(40.367, -3.612), (40.369, -3.608)]),

        wof_poly(90010, Layer::Locality, "Clermont-Ferrand", "", &[], 45.777, 3.087, 0.70, vec![], (45.74, 3.04, 45.82, 3.15)),
        wof_poly(90011, Layer::PostalCode, "63100", "", &[], 45.780, 3.090, 0.40, vec![], (45.74, 3.04, 45.82, 3.15)),
        street_entity("osm:bergougnan", "Avenue Raymond Bergougnan", &[], &[(45.789, 3.095), (45.792, 3.100)]),

        // Compact European commune sharing a rural postal code (`60700`) with a neighboring village
        // 7 km away: `"22 rue Gambetta, 60700 Pont-Sainte-Maxence"` must resolve `"22 Rue Leon Gambetta"`
        // INSIDE Pont-Sainte-Maxence's polygon rather than `"22 Rue Gambetta"` in Sacy-le-Grand!
        wof_poly(90012, Layer::Locality, "Pont-Sainte-Maxence", "", &[], 49.301, 2.604, 0.54, vec![], (49.285, 2.580, 49.320, 2.630)),
        wof_poly(90013, Layer::PostalCode, "60700", "", &[], 49.325, 2.575, 0.35, vec![], (49.280, 2.520, 49.370, 2.640)),
        street_entity("osm:leon_gambetta", "Rue Leon Gambetta", &[], &[(49.304, 2.599), (49.306, 2.602)]),
        street_entity("osm:sacy_gambetta", "Rue Gambetta", &[], &[(49.354, 2.542), (49.356, 2.545)]),
    ];

    let mk_addr = |street: &str, num: &str, city: &str, pc: &str, lat: f64, lon: f64| RawAddress {
        street_norm: normalize_attribute(street),
        street_display: street.into(),
        housenumber: num.into(),
        city: city.into(),
        postcode: pc.into(),
        lat,
        lon,
    };
    let addresses = vec![
        // Queens zone-prefix stored joined ("3113"), plus decoy "31" far along the street
        mk_addr("Ditmars Boulevard", "3113", "Queens", "11105", 40.7765, -73.9095),
        mk_addr("Ditmars Boulevard", "31", "Queens", "11105", 40.7741, -73.9148),
        // Melbourne building range: "2-40 Lygon St" must resolve rooftop "2", NOT joined "240"!
        mk_addr("Lygon Street", "2", "Carlton", "3053", -37.8045, 144.9661),
        mk_addr("Lygon Street", "240", "Carlton", "3053", -37.7960, 144.9678),
        // Vancouver directional swap ("W Broadway" -> "Broadway W")
        mk_addr("Broadway W", "2184", "Vancouver", "V6K 2C8", 49.2636, -123.1545),
        // Austin highway prefixes & divided roadway qualifiers
        mk_addr("West State Highway 71", "7101", "Austin", "78735", 30.2355, -97.8610),
        mk_addr("North Farm to Market 620", "5145", "Austin", "78732", 30.4422, -97.8050),
        mk_addr("South Lamar Boulevard", "4545", "Austin", "78745", 30.2348, -97.7855),
        // Madrid Romance article stripping ("Avenida La Gavia" -> "Avenida Gavia")
        mk_addr("Avenida Gavia", "10", "Madrid", "28051", 40.3680, -3.6100),
        // French `bis` house number (`20 bis` -> `20b`)
        mk_addr("Avenue Raymond Bergougnan", "20b", "Clermont-Ferrand", "63100", 45.7905, 3.0972),
        // Pont-Sainte-Maxence in-town `Rue Leon Gambetta` vs neighboring village `Rue Gambetta`
        mk_addr("Rue Leon Gambetta", "22", "Pont-Sainte-Maxence", "60700", 49.3053, 2.6007),
        mk_addr("Rue Gambetta", "22", "Sacy-le-Grand", "60700", 49.3551, 2.5431),
    ];

    IndexBuilder::new(BuildConfig::default())
        .build(&db_path, entities, addresses, vec![])
        .unwrap();
    let engine = TexspaceEngine::open(&db_path).unwrap();

    // 1. Queens hyphenated house number resolves joined "3113" rooftop.
    let q_queens = engine.query("31-13 Ditmars Blvd, Queens 11105", &QueryOptions::default()).unwrap();
    assert!(!q_queens.results.is_empty());
    assert!(haversine_meters(q_queens.results[0].lat, q_queens.results[0].lon, 40.7765, -73.9095) < 50.0,
        "Queens 31-13 should snap to 3113, got {:?}", q_queens.results[0]);

    // 2. Same-parity ascending building range ("2-40 Lygon St") resolves rooftop "2", NOT "240".
    let q_melb = engine.query("2-40 Lygon Street, Carlton", &QueryOptions::default()).unwrap();
    assert!(!q_melb.results.is_empty());
    assert!(haversine_meters(q_melb.results[0].lat, q_melb.results[0].lon, -37.8045, 144.9661) < 50.0,
        "2-40 Lygon St should snap to 2, not 240; got {:?}", q_melb.results[0]);

    // 3. Directional swap ("2184 W Broadway" -> "Broadway W").
    let q_van = engine.query("2184 W Broadway, Vancouver", &QueryOptions::default()).unwrap();
    assert!(!q_van.results.is_empty());
    assert!(haversine_meters(q_van.results[0].lat, q_van.results[0].lon, 49.2636, -123.1545) < 50.0,
        "2184 W Broadway should match Broadway W, got {:?}", q_van.results[0]);

    // 4. Austin highway prefixes & divided roadway qualifiers + multi-unit masking.
    let q_sh71 = engine.query("7101 W SH 71, Austin, TX 78735", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_sh71.results[0].lat, q_sh71.results[0].lon, 30.2355, -97.8610) < 50.0,
        "SH 71 failed: {:?}", q_sh71.results[0]);
    let q_fm = engine.query("5145 N FM 620, Austin, TX 78732", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_fm.results[0].lat, q_fm.results[0].lon, 30.4422, -97.8050) < 50.0,
        "FM 620 failed: {:?}", q_fm.results[0]);
    let q_nb = engine.query("4545 S Lamar NB Blvd Unit 750 Bldg 7, Austin, TX 78745-1234", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_nb.results[0].lat, q_nb.results[0].lon, 30.2348, -97.7855) < 50.0,
        "NB + multi-unit + ZIP+4 failed: {:?}", q_nb.results[0]);

    // 5. Transit station mid-paren bridging + suffix aliasing + anti-hijack guard.
    let q_ham = engine.query("Hammersmith (H&C Line) Underground Station, London, UK", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_ham.results[0].lat, q_ham.results[0].lon, 51.4936, -0.2251) < 50.0,
        "Hammersmith mid-paren failed: {:?}", q_ham.results[0]);
    let q_peri = engine.query("Perivale Underground Station, London, UK", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_peri.results[0].lat, q_peri.results[0].lon, 51.5366, -0.3232) < 50.0,
        "Perivale must match Perivale Station (not Colindale Underground Station), got {:?}", q_peri.results[0]);

    // 6. Romance article stripping & French `bis` modifier.
    let q_mad = engine.query("Avenida La Gavia 10, Madrid", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_mad.results[0].lat, q_mad.results[0].lon, 40.3680, -3.6100) < 50.0,
        "Avenida La Gavia failed: {:?}", q_mad.results[0]);
    let q_fr = engine.query("20 bis avenue Raymond Bergougnan, 63100 Clermont-Ferrand", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_fr.results[0].lat, q_fr.results[0].lon, 45.7905, 3.0972) < 50.0,
        "French 20 bis failed: {:?}", q_fr.results[0]);

    // 7. Compact-locality polygon containment + omitted given-name street rescue (`Rue Gambetta` -> `Rue Leon Gambetta`).
    let q_psm = engine.query("22 rue Gambetta, 60700 Pont-Sainte-Maxence", &QueryOptions::default()).unwrap();
    assert!(haversine_meters(q_psm.results[0].lat, q_psm.results[0].lon, 49.3053, 2.6007) < 50.0,
        "Pont-Sainte-Maxence must resolve in-town Rue Leon Gambetta (not Sacy-le-Grand), got {:?}", q_psm.results[0]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn geoip_engine_autodiscovery_pip_enrichment_focus_bias_and_adversarial_inputs() {
    use texspace_index::{GeoIpAsnInput, GeoIpBlockInput, GeoIpBuilder};

    let dir = std::env::temp_dir().join(format!(
        "texspace_geoip_e2e_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let shard_a = dir.join("shards").join("us_il");
    let shard_b = dir.join("shards").join("us_or");
    std::fs::create_dir_all(&shard_a).unwrap();
    std::fs::create_dir_all(&shard_b).unwrap();

    // Two identically named cities ("Springfield") in Illinois and Oregon.
    let db_il = shard_a.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &db_il,
            vec![
                wof_poly(91001, Layer::Country, "United States", "US", &[], 39.8, -98.5, 0.99, vec![], (24.0, -125.0, 50.0, -66.0)),
                wof_poly(91002, Layer::Region, "Illinois", "IL", &[], 40.0, -89.2, 0.85, vec![], (36.9, -91.6, 42.6, -87.0)),
                wof_poly(91003, Layer::Locality, "Springfield", "", &[], 39.7817, -89.6501, 0.65, vec![], (39.70, -89.75, 39.86, -89.55)),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let db_or = shard_b.join("core.db");
    IndexBuilder::new(BuildConfig::default())
        .build(
            &db_or,
            vec![
                wof_poly(91001, Layer::Country, "United States", "US", &[], 39.8, -98.5, 0.99, vec![], (24.0, -125.0, 50.0, -66.0)),
                wof_poly(91004, Layer::Region, "Oregon", "OR", &[], 44.0, -120.5, 0.85, vec![], (41.9, -124.7, 46.3, -116.4)),
                wof_poly(91005, Layer::Locality, "Springfield", "", &[], 44.0462, -123.0220, 0.65, vec![], (43.98, -123.10, 44.12, -122.92)),
            ],
            vec![],
            vec![],
        )
        .unwrap();

    let router_path = dir.join("router.db");
    build_router_db(
        &[
            ShardInput { name: "us_il".into(), core_path: db_il, parcels_path: None },
            ShardInput { name: "us_or".into(), core_path: db_or, parcels_path: None },
        ],
        &router_path,
    )
    .unwrap();

    // Build sibling `geoip.db` next to `router.db` — engine must auto-discover it!
    let geoip_path = dir.join("geoip.db");
    GeoIpBuilder::build_from_records(
        &geoip_path,
        &[
            // IPv4 block in Oregon with empty city -> engine reverse PIP should enrich `city = "Springfield"`!
            GeoIpBlockInput {
                start_ip: "198.51.200.0".parse().unwrap(),
                end_ip: "198.51.200.255".parse().unwrap(),
                country_code: "US".into(),
                region: "Oregon".into(),
                city: "".into(),
                postcode: "".into(),
                lat: 44.0462,
                lon: -123.0220,
                accuracy_km: 50,
                timezone: "America/Los_Angeles".into(),
            },
            // IPv6 block in Illinois
            GeoIpBlockInput {
                start_ip: "2600:1900::".parse().unwrap(),
                end_ip: "2600:1900:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap(),
                country_code: "US".into(),
                region: "Illinois".into(),
                city: "Springfield".into(),
                postcode: "62701".into(),
                lat: 39.7817,
                lon: -89.6501,
                accuracy_km: 25,
                timezone: "America/Chicago".into(),
            },
        ],
        &[
            GeoIpAsnInput {
                start_ip: "198.51.200.0".parse().unwrap(),
                end_ip: "198.51.200.255".parse().unwrap(),
                asn: 64500,
                org: "PACIFIC-FIBER".into(),
            },
        ],
        "regression-test",
    )
    .unwrap();

    let engine = TexspaceEngine::open(&dir).unwrap();
    let meta = engine.geoip_metadata().expect("geoip.db must auto-discover next to router.db");
    assert_eq!(meta.ipv4_ranges, 1);
    assert_eq!(meta.ipv6_ranges, 1);
    assert_eq!(meta.asn_ranges, 1);

    // 1. Reverse PIP city enrichment on IPv4 block that had empty city
    let g_or = engine.geoip("198.51.200.42").unwrap();
    assert!(g_or.found);
    assert_eq!(g_or.city.as_deref(), Some("Springfield"));
    assert_eq!(g_or.region.as_deref(), Some("Oregon"));
    assert_eq!(g_or.asn, Some(64500));
    assert_eq!(g_or.org.as_deref(), Some("PACIFIC-FIBER"));

    // 2. IP-biased spatial focus disambiguates `Springfield` toward the caller's GeoIP location!
    let opts_or = QueryOptions {
        focus_point: g_or.lat.zip(g_or.lon),
        ..QueryOptions::default()
    };
    let res_or = engine.query("Springfield", &opts_or).unwrap();
    assert!(!res_or.results.is_empty());
    assert!(
        haversine_meters(res_or.results[0].lat, res_or.results[0].lon, 44.0462, -123.0220) < 5_000.0,
        "Oregon IP focus should select Springfield, OR; got {:?}",
        res_or.results[0]
    );

    let g_il = engine.geoip("2600:1900::1").unwrap();
    let opts_il = QueryOptions {
        focus_point: g_il.lat.zip(g_il.lon),
        ..QueryOptions::default()
    };
    let res_il = engine.query("Springfield", &opts_il).unwrap();
    assert!(
        haversine_meters(res_il.results[0].lat, res_il.results[0].lon, 39.7817, -89.6501) < 5_000.0,
        "Illinois IPv6 focus should select Springfield, IL; got {:?}",
        res_il.results[0]
    );

    // 3. Batch GeoIP handles mix of public IPv4, IPv6, private, and invalid strings cleanly.
    let batch = engine
        .geoip_batch(&[
            "198.51.200.1".to_string(),
            "10.0.0.1".to_string(),
            "not-an-ip".to_string(),
        ])
        .unwrap();
    assert_eq!(batch.len(), 3);
    assert!(batch[0].as_ref().unwrap().found);
    assert!(batch[1].as_ref().unwrap().is_private && !batch[1].as_ref().unwrap().found);
    assert!(batch[2].is_err());

    // 4. Adversarial fuzz inputs: zero panics, zero high-confidence hallucinations.
    let long_garbage = "xyzzy_nonexistent ".repeat(40);
    for weird in [
        "",
        "   \t\n  ",
        "🚀🌍🏠✨",
        "'; DROP TABLE entities; --",
        "999999999999999999999999999999999",
        "---///,,,...",
        long_garbage.as_str(),
    ] {
        let resp = engine.query(weird, &QueryOptions::default()).unwrap();
        for hit in &resp.results {
            assert!(
                hit.confidence < 0.5,
                "adversarial query {weird:?} produced high-confidence hit {hit:?}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_osm_diff_hot_reload_upserts_modifies_and_tombstones_zero_downtime() {
    use texspace_engine::OsmDeltaStore;
    use texspace_ingest::{parse_osc_reader, OsmReplicationState};

    let dir = std::env::temp_dir().join(format!(
        "texspace_live_osm_hotreload_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let core_db = dir.join("core.db");
    let delta_db = dir.join("osm_delta.db");

    // 1. Build immutable base shard with an OSM venue that will later be deleted by a live diff.
    let old_diner = RawEntity {
        source: Source::Osm,
        layer: Layer::Venue,
        source_id: "osm:node:8888".into(),
        name: "Old Corner Diner".into(),
        shortcode: String::new(),
        lat: 37.7740,
        lon: -122.4210,
        popularity: 0.55,
        attributes: vec![normalize_attribute("Old Corner Diner")],
        parents: vec![],
        geometry: Geometry::Point(Point::new(-122.4210, 37.7740)),
        point_radius_m: 120.0,
    };
    IndexBuilder::new(BuildConfig::default())
        .build(
            &core_db,
            vec![
                wof_poly(92001, Layer::Locality, "San Francisco", "SF", &[], 37.7749, -122.4194, 0.90, vec![], (37.70, -122.52, 37.82, -122.35)),
                old_diner,
            ],
            vec![],
            vec![],
        )
        .unwrap();

    // 2. Open live engine BEFORE any `osm_delta.db` exists.
    let engine = TexspaceEngine::open(&core_db).unwrap();
    assert!(engine.osm_delta_metadata().is_none());
    let before_del = engine.query("Old Corner Diner", &QueryOptions::default()).unwrap();
    assert_eq!(before_del.results[0].name, "Old Corner Diner");

    // 3. Apply OSM diff #1 while engine stays open (zero restart): create address + POI, delete node 8888.
    let osc1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<osmChange version="0.6">
  <create>
    <node id="7001" lat="37.7752" lon="-122.4188">
      <tag k="addr:housenumber" v="777"/>
      <tag k="addr:street" v="Nova Market Street"/>
      <tag k="addr:city" v="San Francisco"/>
      <tag k="addr:postcode" v="94103"/>
    </node>
    <node id="7002" lat="37.7760" lon="-122.4180">
      <tag k="name" v="Orbit Espresso"/>
      <tag k="amenity" v="cafe"/>
    </node>
  </create>
  <delete>
    <node id="8888"/>
  </delete>
</osmChange>"#;
    let d1 = parse_osc_reader(osc1.as_bytes(), None).unwrap();
    let cp1 = OsmReplicationState {
        sequence: 500,
        timestamp: "2026-11-30T06:00:00Z".into(),
        source_url: "https://planet.openstreetmap.org/replication/minute".into(),
    };
    OsmDeltaStore::apply_delta(&delta_db, &d1, Some(&cp1)).unwrap();

    // Same live `engine` instance must immediately see created records AND suppress deleted base node!
    let meta1 = engine.osm_delta_metadata().expect("delta must auto-detect");
    assert_eq!(meta1.sequence, Some(500));

    let q_addr = engine
        .query("777 Nova Market St, San Francisco 94103", &QueryOptions::default())
        .unwrap();
    assert!(!q_addr.results.is_empty());
    assert_eq!(q_addr.results[0].housenumber.as_deref(), Some("777"));
    assert!(haversine_meters(q_addr.results[0].lat, q_addr.results[0].lon, 37.7752, -122.4188) < 30.0);

    let q_poi = engine.query("Orbit Espresso", &QueryOptions::default()).unwrap();
    assert!(!q_poi.results.is_empty());
    assert_eq!(q_poi.results[0].name, "Orbit Espresso");

    let after_del = engine.query("Old Corner Diner", &QueryOptions::default()).unwrap();
    assert!(
        !after_del.results.iter().any(|r| r.source_id == "osm:node:8888"),
        "deleted OSM node must be suppressed via tombstone, got {:?}",
        after_del.results
    );

    // 4. Apply OSM diff #2 (<modify> renaming Orbit Espresso -> Orbit Coffee Lab at updated coords).
    let osc2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<osmChange version="0.6">
  <modify>
    <node id="7002" lat="37.7795" lon="-122.4140">
      <tag k="name" v="Orbit Coffee Lab"/>
      <tag k="amenity" v="cafe"/>
    </node>
  </modify>
</osmChange>"#;
    let d2 = parse_osc_reader(osc2.as_bytes(), None).unwrap();
    let cp2 = OsmReplicationState {
        sequence: 501,
        timestamp: "2026-11-30T06:01:00Z".into(),
        source_url: "https://planet.openstreetmap.org/replication/minute".into(),
    };
    OsmDeltaStore::apply_delta(&delta_db, &d2, Some(&cp2)).unwrap();

    assert_eq!(engine.osm_delta_metadata().unwrap().sequence, Some(501));
    let q_mod = engine.query("Orbit Coffee Lab", &QueryOptions::default()).unwrap();
    assert!(!q_mod.results.is_empty());
    assert_eq!(q_mod.results[0].name, "Orbit Coffee Lab");
    assert!(haversine_meters(q_mod.results[0].lat, q_mod.results[0].lon, 37.7795, -122.4140) < 30.0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn automatic_non_latin_romanization_resolves_native_only_streets_in_latin_script() {
    let dir = std::env::temp_dir().join(format!(
        "texspace_romanize_e2e_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("core.db");

    // Entities indexed ONLY with native script names (zero upstream `name:en` aliases!).
    let entities = vec![
        wof_poly(93001, Layer::Locality, "Beijing", "", &["北京市"], 39.9042, 116.4074, 0.97, vec![], (39.75, 116.20, 40.05, 116.60)),
        street_entity("osm:cn_jgm", "建国门外大街", &[], &[(39.9080, 116.4350), (39.9085, 116.4620)]),
        street_entity("osm:cn_wfj", "王府井大街", &[], &[(39.9100, 116.4105), (39.9200, 116.4110)]),
        wof_poly(93002, Layer::Locality, "Moscow", "", &["Москва"], 55.7558, 37.6173, 0.96, vec![], (55.55, 37.35, 55.92, 37.85)),
        street_entity("osm:ru_tv", "Тверская улица", &[], &[(55.7580, 37.6130), (55.7680, 37.6010)]),
        wof_poly(93003, Layer::Locality, "Seoul", "", &["서울"], 37.5665, 126.9780, 0.96, vec![], (37.42, 126.76, 37.70, 127.18)),
        street_entity("osm:kr_gn", "강남대로", &[], &[(37.4950, 127.0280), (37.5150, 127.0210)]),
        wof_poly(93004, Layer::Locality, "Athens", "", &["Αθήνα"], 37.9838, 23.7275, 0.90, vec![], (37.90, 23.65, 38.06, 23.82)),
        street_entity("osm:gr_ermou", "Οδός Ερμού", &[], &[(37.9755, 23.7260), (37.9762, 23.7335)]),
    ];
    IndexBuilder::new(BuildConfig::default())
        .build(&db_path, entities, vec![], vec![])
        .unwrap();
    let engine = TexspaceEngine::open(&db_path).unwrap();

    for (q, expected_name, lat, lon) in [
        ("Jianguomenwai Dajie, Beijing", "建国门外大街", 39.9082, 116.4485),
        ("Jianguomenwai Avenue, Beijing", "建国门外大街", 39.9082, 116.4485),
        ("Wangfujing Street, Beijing", "王府井大街", 39.9150, 116.4107),
        ("Tverskaya Street, Moscow", "Тверская улица", 55.7630, 37.6070),
        ("Tverskaya Ulitsa, Moscow", "Тверская улица", 55.7630, 37.6070),
        ("Gangnam Blvd, Seoul", "강남대로", 37.5050, 127.0245),
        ("Ermou Street, Athens", "Οδός Ερμού", 37.9758, 23.7297),
    ] {
        let resp = engine.query(q, &QueryOptions::default()).unwrap();
        assert!(!resp.results.is_empty(), "empty results for {q}");
        assert_eq!(
            resp.results[0].name, expected_name,
            "query {q:?} should resolve to {expected_name:?}, got {:?}",
            resp.results[0]
        );
        assert!(
            haversine_meters(resp.results[0].lat, resp.results[0].lon, lat, lon) < 2_500.0,
            "query {q:?} too far: {:?}",
            resp.results[0]
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn offline_timezone_auto_discovery_and_geoip_timezone_enrichment() {
    use std::net::{IpAddr, Ipv4Addr};
    use texspace_engine::{
        GeoIpBlockInput, GeoIpBuilder, TimezoneBuilder, TimezonePolygonInput,
    };

    let dir = std::env::temp_dir().join(format!(
        "texspace_tz_geoip_e2e_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let core_db = dir.join("core.db");
    let geoip_db = dir.join("geoip.db");
    let tz_db = dir.join("tz.db");

    // 1. Minimal base shard
    IndexBuilder::new(BuildConfig::default())
        .build(
            &core_db,
            vec![wof_poly(
                94001,
                Layer::Locality,
                "San Francisco",
                "SF",
                &[],
                37.7749,
                -122.4194,
                0.92,
                vec![],
                (37.70, -122.52, 37.82, -122.35),
            )],
            vec![],
            vec![],
        )
        .unwrap();

    // 2. Sibling geoip.db (note: DB-IP City Lite has NO timezone field)
    GeoIpBuilder::build_from_records(
        &geoip_db,
        &[GeoIpBlockInput {
            start_ip: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 0)),
            end_ip: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 255)),
            country_code: "US".into(),
            region: "California".into(),
            city: "Mountain View".into(),
            postcode: String::new(),
            lat: 37.3860,
            lon: -122.0838,
            accuracy_km: 50,
            timezone: String::new(),
        }],
        &[],
        "test-geoip",
    )
    .unwrap();

    // 3. Sibling tz.db covering California (America/Los_Angeles) using real host TZif if present
    // or a minimal synthetic TZif v2 with PST8PDT POSIX footer.
    let la_tzif = std::fs::read("/usr/share/zoneinfo/America/Los_Angeles").unwrap_or_else(|_| {
        let mut b = Vec::new();
        b.extend_from_slice(b"TZif2");
        b.resize(20, 0);
        for v in [0u32, 0, 0, 0, 1, 4] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&(-28800i32).to_be_bytes());
        b.push(0);
        b.push(0);
        b.extend_from_slice(b"PST\0");
        b.extend_from_slice(b"TZif2");
        b.resize(b.len() + 15, 0);
        for v in [0u32, 0, 0, 0, 1, 4] {
            b.extend_from_slice(&v.to_be_bytes());
        }
        b.extend_from_slice(&(-28800i32).to_be_bytes());
        b.push(0);
        b.push(0);
        b.extend_from_slice(b"PST\0");
        b.extend_from_slice(b"\nPST8PDT,M3.2.0,M11.1.0\n");
        b
    });
    let ca_poly = geo::Polygon::new(
        geo::LineString::from(vec![
            (-124.5, 32.5),
            (-114.0, 32.5),
            (-114.0, 42.0),
            (-124.5, 42.0),
            (-124.5, 32.5),
        ]),
        vec![],
    );
    TimezoneBuilder::build_from_records(
        &tz_db,
        &[TimezonePolygonInput {
            tzid: "America/Los_Angeles".into(),
            geometry: Geometry::Polygon(ca_poly),
            tzif: la_tzif,
        }],
        "test-tz",
    )
    .unwrap();

    // 4. Open engine: MUST auto-discover both geoip.db AND tz.db
    let engine = TexspaceEngine::open(&core_db).unwrap();
    let meta = engine.metadata();
    assert!(meta.geoip.is_some(), "geoip.db must auto-discover");
    assert!(meta.timezone.is_some(), "tz.db must auto-discover");

    // 5. Winter (PST, -08:00) vs Summer (PDT, -07:00) evaluation
    let winter = engine.timezone(37.7749, -122.4194, Some(1_705_320_000)).unwrap(); // 2024-01-15T12:00:00Z
    assert_eq!(winter.tzid, "America/Los_Angeles");
    assert_eq!(winter.abbreviation, "PST");
    assert_eq!(winter.utc_offset, "-08:00");
    assert!(!winter.is_dst);
    assert_eq!(winter.local_time, "2024-01-15T04:00:00-08:00");

    let summer = engine.timezone(37.7749, -122.4194, Some(1_721_044_800)).unwrap(); // 2024-07-15T12:00:00Z
    assert_eq!(summer.tzid, "America/Los_Angeles");
    assert_eq!(summer.abbreviation, "PDT");
    assert_eq!(summer.utc_offset, "-07:00");
    assert!(summer.is_dst);
    assert_eq!(summer.local_time, "2024-07-15T05:00:00-07:00");

    // 6. GeoIP lookup automatically enriches missing timezone via tz.db!
    let ip_res = engine.geoip("8.8.8.8").unwrap();
    assert!(ip_res.found);
    assert_eq!(ip_res.city.as_deref(), Some("Mountain View"));
    assert_eq!(
        ip_res.timezone.as_deref(),
        Some("America/Los_Angeles"),
        "geoip must auto-populate timezone from sibling tz.db"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_postcode_anchor_snap_locality_containment_and_apn_guard() {
    let dir = std::env::temp_dir().join(format!("texspace_postcode_loc_apn_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("core.db");
    let parcels_db = dir.join("parcels.db");

    let builder = IndexBuilder::new(BuildConfig::default());
    builder
        .build(
            &db,
            vec![
                wof_poly(
                    95001,
                    Layer::Country,
                    "Testland",
                    "TL",
                    &[],
                    50.0,
                    5.0,
                    0.9,
                    vec![],
                    (49.0, 4.0, 51.0, 6.0),
                ),
                // Compact locality polygon around (50.00, 5.00)
                wof_poly(
                    95002,
                    Layer::Locality,
                    "Southville",
                    "",
                    &[],
                    50.000,
                    5.000,
                    0.50,
                    vec![95001],
                    (49.990, 4.990, 50.010, 5.010),
                ),
                wof_poly(
                    95003,
                    Layer::PostalCode,
                    "2012ST",
                    "",
                    &[],
                    50.002,
                    5.002,
                    0.40,
                    vec![95001, 95002],
                    (49.995, 4.995, 50.008, 5.008),
                ),
                // Street entity spanning Southville + neighboring Northville (4 km north)
                street_entity(
                    "tl:oak",
                    "Oak Lane",
                    &[],
                    &[(50.001, 5.001), (50.003, 5.003)],
                ),
            ],
            vec![
                // Single address inside exact postcode `2012ST` / Southville (`#5`)
                RawAddress {
                    street_norm: "oak ln".into(),
                    street_display: "Oak Lane".into(),
                    housenumber: "5".into(),
                    lat: 50.0020,
                    lon: 5.0020,
                    postcode: "2012ST".into(),
                    city: "Southville".into(),
                },
                // Conflicting-postcode outlier 4 km north in Northville (`#1`, `2082BE`)
                RawAddress {
                    street_norm: "oak ln".into(),
                    street_display: "Oak Lane".into(),
                    housenumber: "1".into(),
                    lat: 50.0400,
                    lon: 5.0020,
                    postcode: "2082BE".into(),
                    city: "Northville".into(),
                },
                // Same-postcode outlier 4 km north outside Southville polygon (`#35`, `2012ST`)
                RawAddress {
                    street_norm: "oak ln".into(),
                    street_display: "Oak Lane".into(),
                    housenumber: "35".into(),
                    lat: 50.0420,
                    lon: 5.0020,
                    postcode: "2012ST".into(),
                    city: "Northville".into(),
                },
                // Second in-locality anchor (`#30`, `2012ST`)
                RawAddress {
                    street_norm: "oak ln".into(),
                    street_display: "Oak Lane".into(),
                    housenumber: "30".into(),
                    lat: 50.0025,
                    lon: 5.0025,
                    postcode: "2012ST".into(),
                    city: "Southville".into(),
                },
            ],
            vec![],
        )
        .unwrap();

    // Add 6-digit APNs `114686` and `156292` to verify CJK/range queries never hijack as APN!
    IndexBuilder::build_parcels_db(
        &db,
        &parcels_db,
        vec![
            RawParcel {
                apn_norm: "114686".into(),
                apn_display: "114686".into(),
                street_norm: None,
                street_display: None,
                from_number: Some("1".into()),
                to_number: Some("1".into()),
                lat: 50.005,
                lon: 5.005,
                postcode: "2012ST".into(),
                geometry: rect_poly(50.0049, 5.0049, 50.0051, 5.0051),
            },
            RawParcel {
                apn_norm: "156292".into(),
                apn_display: "156292".into(),
                street_norm: None,
                street_display: None,
                from_number: Some("2".into()),
                to_number: Some("2".into()),
                lat: 50.006,
                lon: 5.006,
                postcode: "2012ST".into(),
                geometry: rect_poly(50.0059, 5.0059, 50.0061, 5.0061),
            },
        ],
    )
    .unwrap();

    let engine = TexspaceEngine::open(&db).unwrap();
    let opts = QueryOptions {
        limit: 3,
        ..Default::default()
    };

    // 1. Out-of-locality `#35` (4 km north) must be rejected in favor of in-locality interpolation near `#30`
    let r35 = engine.query("35 Oak Lane, 2012ST Southville", &opts).unwrap();
    assert!(!r35.results.is_empty());
    let d35 = haversine_meters(r35.results[0].lat, r35.results[0].lon, 50.0025, 5.0025);
    assert!(
        d35 < 500.0,
        "expected in-locality resolution near Southville, got dist={d35:.1}m ({}, {})",
        r35.results[0].lat,
        r35.results[0].lon
    );

    // 2. CJK query with digits `114` + `68` + `6` must NEVER hijack as 6-digit APN `114686`
    let r_cjk = engine.query("114臺北市內湖區瑞光路68號6樓", &opts).unwrap();
    assert!(
        r_cjk.results.iter().all(|r| r.match_level != "parcel_apn"),
        "CJK address must not falsely match 6-digit APN: {:?}",
        r_cjk.results
    );

    // 3. Ascending house-number range `156-292 Oak Lane` must NEVER hijack as APN `156292`
    let r_rng = engine
        .query("156-292 Oak Lane, 2012ST Southville", &opts)
        .unwrap();
    assert!(
        r_rng.results.iter().all(|r| r.match_level != "parcel_apn"),
        "ascending house-number range must not falsely match APN: {:?}",
        r_rng.results
    );

    // 4. Explicit prefixed `APN 114686` MUST still resolve directly!
    let r_apn = engine.query("APN 114686", &opts).unwrap();
    assert_eq!(r_apn.results[0].match_level, "parcel_apn");
    assert_eq!(r_apn.results[0].apn.as_deref(), Some("114686"));

    let _ = std::fs::remove_dir_all(&dir);
}
