use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Coord, Geometry, LineString, MultiLineString, Point};
use osmpbf::{Element, ElementReader};
use s2rst::s2::{CellId, LatLng, Level};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_text::{is_junk_attribute, normalize_attribute, strip_directional_affix};
use tracing::info;

use crate::{IngestOutput, Layer, RawAddress, RawEntity, Source};

struct KeptWay {
    way_id: i64,
    kind: WayKind,
    display_name: String,
    attrs: Vec<String>,
    node_refs: Vec<i64>,
    addr_housenumber: Option<String>,
    addr_street: Option<String>,
    addr_postcode: Option<String>,
    addr_city: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WayKind {
    Street,
    Landmark,
    Venue,
    AddressOnly,
}

/// Two-pass parallel OSM PBF reader:
/// - Pass 1 (Ways): select named streets/highways, POIs/parks/landmarks, and `addr:*` buildings,
///   skipping `boundary=administrative` (owned by WOF). Collects only referenced node IDs.
/// - Pass 2 (Nodes + DenseNodes): resolves coordinates for referenced way nodes (stored compactly
///   as `(f32, f32)`), plus extracts named POI nodes and `addr:*` address nodes.
/// - Post-pass: merges fragmented OSM street way segments by `(street_norm, S2 level-10 tile)`
///   into clean `MultiLineString` street entities.
pub fn read_osm_pbf(path: &Path) -> Result<IngestOutput> {
    info!(path = %path.display(), "OSM pass 1: scanning ways");

    // Pass 1: collect kept ways in parallel.
    let reader1 = ElementReader::from_path(path)
        .with_context(|| format!("opening OSM PBF {}", path.display()))?;
    let ways: Vec<KeptWay> = reader1.par_map_reduce(
        |elem| match elem {
            Element::Way(way) => classify_way(way).into_iter().collect::<Vec<_>>(),
            _ => Vec::new(),
        },
        Vec::new,
        |mut a, mut b| {
            a.append(&mut b);
            a
        },
    )?;

    // Build sorted unique list of needed node IDs (compact memory footprint even on full CA PBF).
    let mut needed_nodes: Vec<i64> = ways
        .iter()
        .flat_map(|w| w.node_refs.iter().copied())
        .collect();
    needed_nodes.sort_unstable();
    needed_nodes.dedup();
    info!(
        kept_ways = ways.len(),
        needed_nodes = needed_nodes.len(),
        "OSM pass 2: resolving node coordinates and extracting POI/address nodes"
    );

    // Pass 2: resolve needed node coords + extract POI nodes and address nodes in parallel.
    struct Pass2Acc {
        coords: Vec<(i64, f32, f32)>,
        entities: Vec<RawEntity>,
        addresses: Vec<RawAddress>,
    }

    let reader2 = ElementReader::from_path(path)
        .with_context(|| format!("re-opening OSM PBF {}", path.display()))?;
    let pass2 = reader2.par_map_reduce(
        |elem| {
            let mut acc = Pass2Acc {
                coords: Vec::new(),
                entities: Vec::new(),
                addresses: Vec::new(),
            };
            match elem {
                Element::DenseNode(n) => {
                    let id = n.id();
                    let lat = n.lat();
                    let lon = n.lon();
                    if is_valid_lat_lon(lat, lon) {
                        if needed_nodes.binary_search(&id).is_ok() {
                            acc.coords.push((id, lat as f32, lon as f32));
                        }
                        if n.tags().next().is_some() {
                            extract_node_features(
                                id,
                                lat,
                                lon,
                                n.tags(),
                                &mut acc.entities,
                                &mut acc.addresses,
                            );
                        }
                    }
                }
                Element::Node(n) => {
                    let id = n.id();
                    let lat = n.lat();
                    let lon = n.lon();
                    if is_valid_lat_lon(lat, lon) {
                        if needed_nodes.binary_search(&id).is_ok() {
                            acc.coords.push((id, lat as f32, lon as f32));
                        }
                        if n.tags().next().is_some() {
                            extract_node_features(
                                id,
                                lat,
                                lon,
                                n.tags(),
                                &mut acc.entities,
                                &mut acc.addresses,
                            );
                        }
                    }
                }
                _ => {}
            }
            acc
        },
        || Pass2Acc {
            coords: Vec::new(),
            entities: Vec::new(),
            addresses: Vec::new(),
        },
        |mut a, mut b| {
            a.coords.append(&mut b.coords);
            a.entities.append(&mut b.entities);
            a.addresses.append(&mut b.addresses);
            a
        },
    )?;

    // Build sorted coord table for fast binary-search lookup (8+8=16 bytes/entry, zero HashMap overhead).
    let mut coord_table = pass2.coords;
    coord_table.sort_unstable_by_key(|&(id, _, _)| id);

    let lookup_coord = |nid: i64| -> Option<(f64, f64)> {
        coord_table
            .binary_search_by_key(&nid, |&(id, _, _)| id)
            .ok()
            .map(|idx| {
                let (_, la, lo) = coord_table[idx];
                (la as f64, lo as f64)
            })
    };

    let mut entities = pass2.entities;
    let mut addresses = pass2.addresses;

    // Group street way segments by (primary_norm_name, S2 level-10 tile) to merge OSM fragments.
    struct StreetGroup {
        display_name: String,
        first_way_id: i64,
        attrs: HashSet<String>,
        lines: Vec<LineString<f64>>,
    }
    let mut street_groups: HashMap<(String, u64), StreetGroup> = HashMap::new();

    for w in ways {
        let pts: Vec<(f64, f64)> = w
            .node_refs
            .iter()
            .filter_map(|&nid| lookup_coord(nid))
            .collect();
        if pts.is_empty() {
            continue;
        }

        // Compute centroid for building addresses & POIs
        let (sum_lat, sum_lon) = pts
            .iter()
            .fold((0.0, 0.0), |(la, lo), &(a, b)| (la + a, lo + b));
        let clat = sum_lat / (pts.len() as f64);
        let clon = sum_lon / (pts.len() as f64);

        if let (Some(hn), Some(st)) = (w.addr_housenumber.as_deref(), w.addr_street.as_deref()) {
            let hn_norm = crate::oa::normalize_indexed_housenumber(hn);
            let st_norm = normalize_attribute(st);
            if !hn_norm.is_empty() && !is_junk_attribute(&st_norm) && is_valid_lat_lon(clat, clon) {
                addresses.push(RawAddress {
                    street_norm: st_norm,
                    street_display: st.to_string(),
                    housenumber: hn_norm,
                    lat: clat,
                    lon: clon,
                    postcode: w.addr_postcode.clone().unwrap_or_default(),
                    city: w.addr_city.clone().unwrap_or_default(),
                });
            }
        }

        match w.kind {
            WayKind::AddressOnly => {}
            WayKind::Street => {
                if pts.len() < 2 || w.attrs.is_empty() {
                    continue;
                }
                let primary = w.attrs[0].clone();
                let tile = CellId::from_lat_lng(&LatLng::from_degrees(clat, clon))
                    .parent_at_level(Level::new(10))
                    .0;
                let line = LineString::new(
                    pts.iter()
                        .map(|&(la, lo)| Coord { x: lo, y: la })
                        .collect(),
                );
                let grp = street_groups
                    .entry((primary, tile))
                    .or_insert_with(|| StreetGroup {
                        display_name: w.display_name.clone(),
                        first_way_id: w.way_id,
                        attrs: HashSet::new(),
                        lines: Vec::new(),
                    });
                for a in w.attrs {
                    grp.attrs.insert(a);
                }
                grp.lines.push(line);
            }
            WayKind::Landmark | WayKind::Venue => {
                if w.attrs.is_empty() || !is_valid_lat_lon(clat, clon) {
                    continue;
                }
                let layer = if w.kind == WayKind::Landmark {
                    Layer::Landmark
                } else {
                    Layer::Venue
                };
                // Use Point for small buildings/venues, LineString/Polygon-like bbox for large parks.
                let geom = if pts.len() >= 3 && layer == Layer::Landmark {
                    let mut coords: Vec<Coord<f64>> =
                        pts.iter().map(|&(la, lo)| Coord { x: lo, y: la }).collect();
                    if coords.first() != coords.last() {
                        coords.push(coords[0]);
                    }
                    Geometry::Polygon(geo::Polygon::new(LineString::new(coords), vec![]))
                } else {
                    Geometry::Point(Point::new(clon, clat))
                };
                entities.push(RawEntity {
                    source: Source::Osm,
                    layer,
                    source_id: format!("osm:way:{}", w.way_id),
                    name: w.display_name,
                    shortcode: String::new(),
                    lat: clat,
                    lon: clon,
                    popularity: if layer == Layer::Landmark { 0.45 } else { 0.25 },
                    attributes: w.attrs,
                    parents: Vec::new(),
                    geometry: geom,
                    point_radius_m: layer.default_point_radius_m(),
                });
            }
        }
    }

    let merged_streets = street_groups.len();
    for ((_, _), grp) in street_groups {
        // Representative midpoint of the merged street group
        let first_coord = grp.lines[0].0[grp.lines[0].0.len() / 2];
        let mut attrs: Vec<String> = grp.attrs.into_iter().collect();
        attrs.sort();
        let geom = if grp.lines.len() == 1 {
            Geometry::LineString(grp.lines.into_iter().next().unwrap())
        } else {
            Geometry::MultiLineString(MultiLineString::new(grp.lines))
        };
        entities.push(RawEntity {
            source: Source::Osm,
            layer: Layer::Street,
            source_id: format!("osm:street:{}", grp.first_way_id),
            name: grp.display_name,
            shortcode: String::new(),
            lat: first_coord.y,
            lon: first_coord.x,
            popularity: 0.35,
            attributes: attrs,
            parents: Vec::new(),
            geometry: geom,
            point_radius_m: Layer::Street.default_point_radius_m(),
        });
    }

    info!(
        merged_streets,
        total_osm_entities = entities.len(),
        osm_addresses = addresses.len(),
        "ingested OSM PBF"
    );
    Ok(IngestOutput {
        entities,
        addresses,
    })
}

/// High-throughput 2-pass parallel OSM PBF address-only extractor.
/// Skips all non-address streets and POIs, cutting memory by ~10× on multi-GB Geofabrik extracts
/// (Russia, India, China, Ukraine, Turkey, etc.). Extracts both standalone address nodes and
/// Lightweight OSM POI record extracted alongside `addr:*` rooftops in a single PBF pass.
#[derive(Debug, Clone)]
pub struct OsmPoiRecord {
    pub id: String,
    pub name: String,
    pub category: String,
    pub lat: f64,
    pub lon: f64,
    pub alt_names: String,
    pub brand: String,
}

fn collect_osm_alt_names(primary: &str, fields: [Option<&str>; 4]) -> String {
    let mut alts: Vec<&str> = Vec::new();
    for s in fields.into_iter().flatten() {
        for part in s.split(';') {
            let pt = part.trim();
            if !pt.is_empty() && pt != primary && !alts.contains(&pt) {
                alts.push(pt);
            }
        }
    }
    alts.join("|").replace(['\t', '\n', '\r'], " ")
}

fn classify_osm_poi_category<'a>(tags: &[(&'a str, &'a str)]) -> Option<&'static str> {
    for &(k, v) in tags {
        match k {
            "amenity" => match v {
                "school" => return Some("school"),
                "kindergarten" => return Some("kindergarten"),
                "college" => return Some("college"),
                "university" => return Some("university"),
                "hospital" => return Some("hospital"),
                "clinic" => return Some("clinic"),
                "library" => return Some("library"),
                "community_centre" | "social_centre" => return Some("community_center"),
                "arts_centre" => return Some("cultural_center"),
                "theatre" => return Some("theater"),
                "cinema" => return Some("cinema"),
                "townhall" => return Some("city_hall"),
                "courthouse" => return Some("courthouse"),
                "fire_station" => return Some("fire_station"),
                "police" => return Some("police"),
                "post_office" => return Some("post_office"),
                "embassy" => return Some("embassy"),
                "marketplace" => return Some("public_market"),
                "bus_station" => return Some("bus_station"),
                "ferry_terminal" => return Some("ferry"),
                "restaurant" => return Some("restaurant"),
                "cafe" => return Some("cafe"),
                "bar" => return Some("bar"),
                "pub" => return Some("pub"),
                "fast_food" => return Some("fast_food_restaurant"),
                "ice_cream" => return Some("ice_cream"),
                _ => {}
            },
            "leisure" => match v {
                "park" | "nature_reserve" => return Some("park"),
                "sports_centre" | "sports_hall" => return Some("sports_center"),
                "stadium" => return Some("stadium"),
                "garden" => return Some("botanical_garden"),
                "swimming_pool" => return Some("swimming_pool"),
                "marina" => return Some("marina"),
                _ => {}
            },
            "tourism" => match v {
                "museum" => return Some("museum"),
                "attraction" => return Some("attraction"),
                "gallery" => return Some("art_gallery"),
                "zoo" => return Some("zoo"),
                "aquarium" => return Some("aquarium"),
                "hotel" => return Some("hotel"),
                _ => {}
            },
            "historic" => match v {
                "monument" => return Some("monument"),
                "memorial" => return Some("memorial"),
                "castle" => return Some("castle"),
                "palace" => return Some("palace"),
                _ => {}
            },
            "shop" => match v {
                "supermarket" => return Some("supermarket"),
                "bakery" => return Some("bakery"),
                "butcher" => return Some("butcher"),
                "department_store" => return Some("department_store"),
                "mall" => return Some("mall"),
                "books" => return Some("bookstore"),
                "convenience" => return Some("convenience_store"),
                "hardware" => return Some("hardware_store"),
                "chemist" => return Some("pharmacy"),
                _ => {}
            },
            "railway" if matches!(v, "station" | "halt") => return Some("train_station"),
            "aeroway" if v == "aerodrome" => return Some("airport"),
            _ => {}
        }
    }
    None
}

/// Fast, low-RAM extractor for `addr:*` rooftop points from massive regional/country `.osm.pbf`
/// files (e.g. Germany, Great Britain, Ireland, Italy, Spain, Poland) without building street
/// polylines or entity graphs.
pub fn read_osm_addresses_only(path: &Path) -> Result<Vec<RawAddress>> {
    Ok(read_osm_addresses_and_pois(path, false)?.0)
}

/// Single-pass-per-stage extractor returning both `addr:*` rooftops and (optionally) authoritative
/// OSM civic & commercial POIs in Overture-compatible TSV schema with `osm:` source IDs.
pub fn read_osm_addresses_and_pois(
    path: &Path,
    extract_pois: bool,
) -> Result<(Vec<RawAddress>, Vec<OsmPoiRecord>)> {
    struct AddrWay {
        node_refs: Vec<i64>,
        housenumber: String,
        street: String,
        postcode: String,
        city: String,
    }
    struct PoiWay {
        id: i64,
        node_refs: Vec<i64>,
        name: String,
        category: String,
        alt_names: String,
        brand: String,
    }
    struct Pass1 {
        addr_ways: Vec<AddrWay>,
        poi_ways: Vec<PoiWay>,
    }

    info!(path = %path.display(), extract_pois, "OSM fast pass 1: scanning addr:* and POI ways");
    let reader1 = ElementReader::from_path(path)
        .with_context(|| format!("opening OSM PBF {}", path.display()))?;
    let pass1: Pass1 = reader1.par_map_reduce(
        |elem| {
            let mut acc = Pass1 {
                addr_ways: Vec::new(),
                poi_ways: Vec::new(),
            };
            if let Element::Way(way) = elem {
                let mut hn: Option<&str> = None;
                let mut consc: Option<&str> = None;
                let mut st: Option<&str> = None;
                let mut place: Option<&str> = None;
                let mut suburb: Option<&str> = None;
                let mut pc: Option<&str> = None;
                let mut city: Option<&str> = None;
                let mut name: Option<&str> = None;
                let mut name_en: Option<&str> = None;
                let mut alt_name: Option<&str> = None;
                let mut official_name: Option<&str> = None;
                let mut short_name: Option<&str> = None;
                let mut brand: Option<&str> = None;
                let mut poi_tags: Vec<(&str, &str)> = Vec::new();
                for (k, v) in way.tags() {
                    match k {
                        "addr:housenumber" => hn = Some(v),
                        "addr:conscriptionnumber" => consc = Some(v),
                        "addr:street" => st = Some(v),
                        "addr:place" => place = Some(v),
                        "addr:suburb" | "addr:neighbourhood" | "addr:quarter" => {
                            if suburb.is_none() {
                                suburb = Some(v);
                            }
                        }
                        "addr:postcode" => pc = Some(v),
                        "addr:city" => city = Some(v),
                        "name" if extract_pois => name = Some(v),
                        "name:en" if extract_pois => name_en = Some(v),
                        "alt_name" if extract_pois => alt_name = Some(v),
                        "official_name" if extract_pois => official_name = Some(v),
                        "short_name" if extract_pois => short_name = Some(v),
                        "brand" if extract_pois => brand = Some(v),
                        "amenity" | "leisure" | "tourism" | "historic" | "shop" | "railway"
                        | "aeroway"
                            if extract_pois =>
                        {
                            poi_tags.push((k, v));
                        }
                        _ => {}
                    }
                }
                let mut refs_opt: Option<Vec<i64>> = None;
                if let (Some(hn_raw), Some(st_raw)) = (hn.or(consc), st.or(place).or(suburb)) {
                    let node_refs: Vec<i64> = way.refs().collect();
                    if !node_refs.is_empty() {
                        refs_opt = Some(node_refs.clone());
                        acc.addr_ways.push(AddrWay {
                            node_refs,
                            housenumber: hn_raw.to_string(),
                            street: st_raw.to_string(),
                            postcode: pc.unwrap_or_default().to_string(),
                            city: city.unwrap_or_default().to_string(),
                        });
                    }
                }
                if extract_pois {
                    if let (Some(nm), Some(cat)) = (name, classify_osm_poi_category(&poi_tags)) {
                        let nm_trim = nm.trim();
                        if nm_trim.len() >= 2 && nm_trim.len() <= 90 {
                            let node_refs = refs_opt.unwrap_or_else(|| way.refs().collect());
                            if !node_refs.is_empty() {
                                let alt_names = collect_osm_alt_names(
                                    nm_trim,
                                    [name_en, alt_name, official_name, short_name],
                                );
                                acc.poi_ways.push(PoiWay {
                                    id: way.id(),
                                    node_refs,
                                    name: nm_trim.replace(['\t', '\n', '\r'], " "),
                                    category: cat.to_string(),
                                    alt_names,
                                    brand: brand
                                        .unwrap_or_default()
                                        .trim()
                                        .replace(['\t', '\n', '\r'], " "),
                                });
                            }
                        }
                    }
                }
            }
            acc
        },
        || Pass1 {
            addr_ways: Vec::new(),
            poi_ways: Vec::new(),
        },
        |mut a, mut b| {
            a.addr_ways.append(&mut b.addr_ways);
            a.poi_ways.append(&mut b.poi_ways);
            a
        },
    )?;

    let ways = pass1.addr_ways;
    let poi_ways = pass1.poi_ways;
    let mut needed_nodes: Vec<i64> = ways
        .iter()
        .flat_map(|w| w.node_refs.iter().copied())
        .chain(poi_ways.iter().flat_map(|w| w.node_refs.iter().copied()))
        .collect();
    needed_nodes.sort_unstable();
    needed_nodes.dedup();

    info!(
        addr_ways = ways.len(),
        poi_ways = poi_ways.len(),
        needed_nodes = needed_nodes.len(),
        "OSM fast pass 2: resolving way centroids and extracting addr:* / POI nodes"
    );

    struct Pass2 {
        coords: Vec<(i64, f32, f32)>,
        addresses: Vec<RawAddress>,
        pois: Vec<OsmPoiRecord>,
    }

    let push_addr = |out: &mut Vec<RawAddress>,
                     hn_raw: &str,
                     st_raw: &str,
                     pc_raw: &str,
                     city_raw: &str,
                     lat: f64,
                     lon: f64| {
        let st_norm = normalize_attribute(st_raw);
        if is_junk_attribute(&st_norm) || !is_valid_lat_lon(lat, lon) {
            return;
        }
        // Handle multi-housenumber tags like `"12;14"` cleanly (cap at 6 per building/node),
        // preserving internal `-` / `/` range/unit separators instead of smashing `"7-9"` -> `"79"`.
        for part in hn_raw.split(';').take(6) {
            let hn_norm = crate::oa::normalize_indexed_housenumber(part.trim());
            if !hn_norm.is_empty() {
                out.push(RawAddress {
                    street_norm: st_norm.clone(),
                    street_display: st_raw.trim().to_string(),
                    housenumber: hn_norm,
                    lat,
                    lon,
                    postcode: pc_raw.trim().to_string(),
                    city: city_raw.trim().to_string(),
                });
            }
        }
    };

    let reader2 = ElementReader::from_path(path)
        .with_context(|| format!("re-opening OSM PBF {}", path.display()))?;
    let pass2 = reader2.par_map_reduce(
        |elem| {
            let mut acc = Pass2 {
                coords: Vec::new(),
                addresses: Vec::new(),
                pois: Vec::new(),
            };
            let handle_node = |acc: &mut Pass2,
                               id: i64,
                               lat: f64,
                               lon: f64,
                               tags: Vec<(&str, &str)>| {
                if !is_valid_lat_lon(lat, lon) {
                    return;
                }
                if needed_nodes.binary_search(&id).is_ok() {
                    acc.coords.push((id, lat as f32, lon as f32));
                }
                let mut hn: Option<&str> = None;
                let mut consc: Option<&str> = None;
                let mut st: Option<&str> = None;
                let mut place: Option<&str> = None;
                let mut suburb: Option<&str> = None;
                let mut pc: Option<&str> = None;
                let mut city: Option<&str> = None;
                let mut name: Option<&str> = None;
                let mut name_en: Option<&str> = None;
                let mut alt_name: Option<&str> = None;
                let mut official_name: Option<&str> = None;
                let mut short_name: Option<&str> = None;
                let mut brand: Option<&str> = None;
                for &(k, v) in &tags {
                    match k {
                        "addr:housenumber" => hn = Some(v),
                        "addr:conscriptionnumber" => consc = Some(v),
                        "addr:street" => st = Some(v),
                        "addr:place" => place = Some(v),
                        "addr:suburb" | "addr:neighbourhood" | "addr:quarter" => {
                            if suburb.is_none() {
                                suburb = Some(v);
                            }
                        }
                        "addr:postcode" => pc = Some(v),
                        "addr:city" => city = Some(v),
                        "name" if extract_pois => name = Some(v),
                        "name:en" if extract_pois => name_en = Some(v),
                        "alt_name" if extract_pois => alt_name = Some(v),
                        "official_name" if extract_pois => official_name = Some(v),
                        "short_name" if extract_pois => short_name = Some(v),
                        "brand" if extract_pois => brand = Some(v),
                        _ => {}
                    }
                }
                if let (Some(h), Some(s)) = (hn.or(consc), st.or(place).or(suburb)) {
                    push_addr(
                        &mut acc.addresses,
                        h,
                        s,
                        pc.unwrap_or_default(),
                        city.unwrap_or_default(),
                        lat,
                        lon,
                    );
                }
                if extract_pois {
                    if let (Some(nm), Some(cat)) = (name, classify_osm_poi_category(&tags)) {
                        let nm_trim = nm.trim();
                        if nm_trim.len() >= 2 && nm_trim.len() <= 90 {
                            let alt_names = collect_osm_alt_names(
                                nm_trim,
                                [name_en, alt_name, official_name, short_name],
                            );
                            acc.pois.push(OsmPoiRecord {
                                id: format!("osm:n{id}"),
                                name: nm_trim.replace(['\t', '\n', '\r'], " "),
                                category: cat.to_string(),
                                lat,
                                lon,
                                alt_names,
                                brand: brand
                                    .unwrap_or_default()
                                    .trim()
                                    .replace(['\t', '\n', '\r'], " "),
                            });
                        }
                    }
                }
            };
            match elem {
                Element::DenseNode(n) => {
                    let tags: Vec<(&str, &str)> = n.tags().collect();
                    handle_node(&mut acc, n.id(), n.lat(), n.lon(), tags);
                }
                Element::Node(n) => {
                    let tags: Vec<(&str, &str)> = n.tags().collect();
                    handle_node(&mut acc, n.id(), n.lat(), n.lon(), tags);
                }
                _ => {}
            }
            acc
        },
        || Pass2 {
            coords: Vec::new(),
            addresses: Vec::new(),
            pois: Vec::new(),
        },
        |mut a, mut b| {
            a.coords.append(&mut b.coords);
            a.addresses.append(&mut b.addresses);
            a.pois.append(&mut b.pois);
            a
        },
    )?;

    let mut coord_table = pass2.coords;
    coord_table.sort_unstable_by_key(|&(id, _, _)| id);

    let mut addresses = pass2.addresses;
    for w in ways {
        let mut sum_lat = 0.0f64;
        let mut sum_lon = 0.0f64;
        let mut cnt = 0usize;
        for &nid in &w.node_refs {
            if let Ok(idx) = coord_table.binary_search_by_key(&nid, |&(id, _, _)| id) {
                let (_, la, lo) = coord_table[idx];
                sum_lat += la as f64;
                sum_lon += lo as f64;
                cnt += 1;
            }
        }
        if cnt == 0 {
            continue;
        }
        let clat = sum_lat / (cnt as f64);
        let clon = sum_lon / (cnt as f64);
        push_addr(
            &mut addresses,
            &w.housenumber,
            &w.street,
            &w.postcode,
            &w.city,
            clat,
            clon,
        );
    }

    let mut pois = pass2.pois;
    for w in poi_ways {
        let mut sum_lat = 0.0f64;
        let mut sum_lon = 0.0f64;
        let mut cnt = 0usize;
        for &nid in &w.node_refs {
            if let Ok(idx) = coord_table.binary_search_by_key(&nid, |&(id, _, _)| id) {
                let (_, la, lo) = coord_table[idx];
                sum_lat += la as f64;
                sum_lon += lo as f64;
                cnt += 1;
            }
        }
        if cnt == 0 {
            continue;
        }
        let clat = sum_lat / (cnt as f64);
        let clon = sum_lon / (cnt as f64);
        if is_valid_lat_lon(clat, clon) {
            pois.push(OsmPoiRecord {
                id: format!("osm:w{}", w.id),
                name: w.name,
                category: w.category,
                lat: clat,
                lon: clon,
                alt_names: w.alt_names,
                brand: w.brand,
            });
        }
    }

    info!(
        osm_addresses = addresses.len(),
        osm_pois = pois.len(),
        "extracted OSM rooftop addresses & POIs (fast path)"
    );
    Ok((addresses, pois))
}

fn classify_way(way: osmpbf::Way<'_>) -> Option<KeptWay> {
    let mut name: Option<String> = None;
    let mut alt_names: Vec<String> = Vec::new();
    let mut highway: Option<String> = None;
    let mut road_ref: Option<String> = None;
    let mut is_landmark = false;
    let mut is_venue = false;
    let mut is_admin_boundary = false;
    let mut addr_hn: Option<String> = None;
    let mut addr_st: Option<String> = None;
    let mut addr_pc: Option<String> = None;
    let mut addr_city: Option<String> = None;

    for (k, v) in way.tags() {
        match k {
            "boundary" if v == "administrative" => is_admin_boundary = true,
            "name" | "name:en" => {
                if name.is_none() || k == "name" {
                    name = Some(v.to_string());
                }
            }
            "alt_name" | "short_name" | "official_name" | "loc_name" => {
                for part in v.split(';') {
                    alt_names.push(part.trim().to_string());
                }
            }
            "highway" => highway = Some(v.to_string()),
            "ref" => road_ref = Some(v.to_string()),
            "leisure"
                if matches!(
                    v,
                    "park" | "nature_reserve" | "stadium" | "golf_course" | "marina" | "garden"
                ) =>
            {
                is_landmark = true;
            }
            "tourism"
                if matches!(
                    v,
                    "attraction" | "museum" | "zoo" | "theme_park" | "viewpoint" | "hotel"
                ) =>
            {
                is_landmark = true;
            }
            "aeroway" if matches!(v, "aerodrome" | "terminal") => is_landmark = true,
            "natural" if matches!(v, "beach" | "bay" | "peak" | "water") => is_landmark = true,
            "amenity"
                if matches!(
                    v,
                    "university"
                        | "college"
                        | "hospital"
                        | "school"
                        | "library"
                        | "townhall"
                        | "courthouse"
                        | "theatre"
                        | "cinema"
                        | "arts_centre"
                        | "ferry_terminal"
                        | "bus_station"
                        | "marketplace"
                        | "restaurant"
                        | "cafe"
                ) =>
            {
                if matches!(
                    v,
                    "university" | "college" | "hospital" | "townhall" | "ferry_terminal"
                ) {
                    is_landmark = true;
                } else {
                    is_venue = true;
                }
            }
            "railway" if matches!(v, "station" | "halt" | "subway_entrance") => {
                is_landmark = true;
            }
            "shop" if matches!(v, "mall" | "department_store" | "supermarket") => {
                is_venue = true;
            }
            "addr:housenumber" => addr_hn = Some(v.to_string()),
            "addr:street" => addr_st = Some(v.to_string()),
            "addr:place" if addr_st.is_none() => addr_st = Some(v.to_string()),
            "addr:postcode" => addr_pc = Some(v.to_string()),
            "addr:city" => addr_city = Some(v.to_string()),
            _ => {}
        }
    }

    if is_admin_boundary {
        return None;
    }

    let has_addr = addr_hn.is_some() && addr_st.is_some();

    let is_drivable_street = highway.as_deref().is_some_and(|h| {
        matches!(
            h,
            "motorway"
                | "trunk"
                | "primary"
                | "secondary"
                | "tertiary"
                | "unclassified"
                | "residential"
                | "living_street"
                | "pedestrian"
                | "road"
                | "motorway_link"
                | "trunk_link"
        )
    });

    let mut attrs: Vec<String> = Vec::new();
    let mut display_name = name.clone().unwrap_or_default();

    let kind = if is_drivable_street && (name.is_some() || road_ref.is_some()) {
        if let Some(ref nm) = name {
            push_street_attr(&mut attrs, nm);
        }
        if let Some(ref rf) = road_ref {
            for part in rf.split(';') {
                let p = part.trim();
                if display_name.is_empty() {
                    display_name = p.to_string();
                }
                push_highway_ref_attrs(&mut attrs, p);
            }
        }
        for alt in &alt_names {
            push_street_attr(&mut attrs, alt);
        }
        WayKind::Street
    } else if (is_landmark || is_venue) && name.is_some() {
        if let Some(ref nm) = name {
            push_clean_attr(&mut attrs, nm);
        }
        for alt in &alt_names {
            push_clean_attr(&mut attrs, alt);
        }
        if is_landmark {
            WayKind::Landmark
        } else {
            WayKind::Venue
        }
    } else if has_addr {
        WayKind::AddressOnly
    } else {
        return None;
    };

    if kind != WayKind::AddressOnly && attrs.is_empty() && !has_addr {
        return None;
    }

    let node_refs: Vec<i64> = way.refs().collect();
    if node_refs.is_empty() {
        return None;
    }

    Some(KeptWay {
        way_id: way.id(),
        kind: if attrs.is_empty() {
            WayKind::AddressOnly
        } else {
            kind
        },
        display_name,
        attrs,
        node_refs,
        addr_housenumber: addr_hn,
        addr_street: addr_st,
        addr_postcode: addr_pc,
        addr_city,
    })
}

fn extract_node_features<'a>(
    node_id: i64,
    lat: f64,
    lon: f64,
    tags: impl Iterator<Item = (&'a str, &'a str)>,
    entities: &mut Vec<RawEntity>,
    addresses: &mut Vec<RawAddress>,
) {
    let mut name: Option<&str> = None;
    let mut alt_names: Vec<&str> = Vec::new();
    let mut is_landmark = false;
    let mut is_venue = false;
    let mut is_wof_place = false;
    let mut addr_hn: Option<&str> = None;
    let mut addr_st: Option<&str> = None;
    let mut addr_pc: Option<&str> = None;
    let mut addr_city: Option<&str> = None;

    for (k, v) in tags {
        match k {
            "name" => name = Some(v),
            "alt_name" | "short_name" => alt_names.push(v),
            "place"
                if matches!(
                    v,
                    "country"
                        | "state"
                        | "region"
                        | "county"
                        | "city"
                        | "town"
                        | "village"
                        | "suburb"
                        | "neighbourhood"
                        | "quarter"
                        | "hamlet"
                ) =>
            {
                is_wof_place = true;
            }
            "tourism"
                if matches!(
                    v,
                    "attraction" | "museum" | "zoo" | "theme_park" | "viewpoint" | "hotel"
                ) =>
            {
                is_landmark = true;
            }
            "railway" if matches!(v, "station" | "halt" | "tram_stop" | "subway_entrance") => {
                is_landmark = true;
            }
            "aeroway" if matches!(v, "aerodrome" | "terminal") => is_landmark = true,
            "natural" if matches!(v, "peak" | "beach" | "bay" | "volcano") => is_landmark = true,
            "leisure" if matches!(v, "park" | "stadium" | "marina" | "garden") => {
                is_landmark = true;
            }
            "amenity"
                if matches!(
                    v,
                    "university"
                        | "college"
                        | "hospital"
                        | "library"
                        | "townhall"
                        | "courthouse"
                        | "theatre"
                        | "cinema"
                        | "ferry_terminal"
                        | "bus_station"
                        | "restaurant"
                        | "cafe"
                        | "bar"
                        | "pub"
                        | "bank"
                        | "pharmacy"
                        | "school"
                        | "post_office"
                ) =>
            {
                if matches!(
                    v,
                    "university" | "college" | "hospital" | "townhall" | "ferry_terminal"
                ) {
                    is_landmark = true;
                } else {
                    is_venue = true;
                }
            }
            "shop" if matches!(v, "mall" | "supermarket" | "department_store" | "books") => {
                is_venue = true;
            }
            "addr:housenumber" => addr_hn = Some(v),
            "addr:street" => addr_st = Some(v),
            "addr:place" if addr_st.is_none() => addr_st = Some(v),
            "addr:postcode" => addr_pc = Some(v),
            "addr:city" => addr_city = Some(v),
            _ => {}
        }
    }

    if let (Some(hn), Some(st)) = (addr_hn, addr_st) {
        let hn_norm = crate::oa::normalize_indexed_housenumber(hn);
        let st_norm = normalize_attribute(st);
        if !hn_norm.is_empty() && !is_junk_attribute(&st_norm) {
            addresses.push(RawAddress {
                street_norm: st_norm,
                street_display: st.to_string(),
                housenumber: hn_norm,
                lat,
                lon,
                postcode: addr_pc.unwrap_or_default().to_string(),
                city: addr_city.unwrap_or_default().to_string(),
            });
        }
    }

    if is_wof_place || (!is_landmark && !is_venue) {
        return;
    }

    let Some(nm) = name else {
        return;
    };
    let mut attrs = Vec::new();
    push_clean_attr(&mut attrs, nm);
    for alt in alt_names {
        for part in alt.split(';') {
            push_clean_attr(&mut attrs, part.trim());
        }
    }
    if attrs.is_empty() {
        return;
    }

    let layer = if is_landmark {
        Layer::Landmark
    } else {
        Layer::Venue
    };
    entities.push(RawEntity {
        source: Source::Osm,
        layer,
        source_id: format!("osm:node:{node_id}"),
        name: nm.to_string(),
        shortcode: String::new(),
        lat,
        lon,
        popularity: if is_landmark { 0.40 } else { 0.20 },
        attributes: attrs,
        parents: Vec::new(),
        geometry: Geometry::Point(Point::new(lon, lat)),
        point_radius_m: layer.default_point_radius_m(),
    });
}

fn push_clean_attr(out: &mut Vec<String>, raw: &str) {
    let norm = normalize_attribute(raw);
    if !is_junk_attribute(&norm) && !out.contains(&norm) {
        out.push(norm);
    }
}

/// Index a street name plus its directional-stripped alias (e.g., `"n highland ave"` -> also
/// `"highland ave"` so queries omitting `N`/`S`/`E`/`W` still intersect properly).
fn push_street_attr(out: &mut Vec<String>, raw: &str) {
    let norm = normalize_attribute(raw);
    if is_junk_attribute(&norm) {
        return;
    }
    if !out.contains(&norm) {
        out.push(norm.clone());
    }
    if let Some(stripped) = strip_directional_affix(&norm) {
        if !is_junk_attribute(&stripped) && !out.contains(&stripped) {
            out.push(stripped);
        }
    }
}

/// Index OSM highway `ref` tags in both spaced and compact forms, including Hawaii Interstate
/// prefixes (`"I H-1"` -> `"i h 1"`, `"ih1"`, `"h 1"`, `"h1"`).
fn push_highway_ref_attrs(out: &mut Vec<String>, raw_ref: &str) {
    let norm = normalize_attribute(raw_ref);
    if is_junk_attribute(&norm) {
        return;
    }
    let mut variants = vec![norm.clone()];
    // Hawaii Interstates are tagged `I H-1`, `I-H1`, `I H-2`, `I H-3`, `I H-201` in OSM.
    if let Some(rest) = norm.strip_prefix("i h ") {
        if !rest.is_empty() {
            variants.push(format!("h {rest}"));
        }
    } else if let Some(rest) = norm.strip_prefix("i h") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            variants.push(format!("h {rest}"));
            variants.push(format!("h{rest}"));
        }
    }
    for v in variants {
        if !is_junk_attribute(&v) && !out.contains(&v) {
            out.push(v.clone());
        }
        let compact: String = v.chars().filter(|&c| c != ' ').collect();
        if compact.len() >= 2
            && compact.chars().any(|c| c.is_ascii_alphabetic())
            && compact.chars().any(|c| c.is_ascii_digit())
            && !is_junk_attribute(&compact)
            && !out.contains(&compact)
        {
            out.push(compact);
        }
    }
}
