//! Streaming pure-Rust OpenStreetMap `.osc` / `.osc.gz` replication diff parser and
//! replication state codec (`state.txt`, 3-level sequence paths).
//!
//! Supports official OSM planet replication streams (`minute`, `hour`, `day`) and regional
//! Geofabrik replication feeds without requiring `osmosis`, `pyosmium`, or PostgreSQL.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use geo::{Coord, Geometry, LineString, Point};
use serde::{Deserialize, Serialize};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_text::{
    is_junk_attribute, normalize_attribute, normalize_housenumber, strip_directional_affix,
};

use crate::{Layer, RawAddress, RawEntity, Source};

/// OSM replication stream checkpoint (`state.txt`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsmReplicationState {
    pub sequence: u64,
    pub timestamp: String,
    #[serde(default)]
    pub source_url: String,
}

/// Action section in an `.osc` changefile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsmChangeAction {
    Create,
    Modify,
    Delete,
}

/// OSM primitive type handled by incremental geocoder updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsmElemType {
    Node,
    Way,
}

impl OsmElemType {
    pub fn source_id(self, osm_id: i64) -> String {
        match self {
            Self::Node => format!("osm:node:{osm_id}"),
            Self::Way => format!("osm:way:{osm_id}"),
        }
    }
}

/// Single parsed change element from an `.osc` changefile.
#[derive(Clone, Debug)]
pub struct OsmDiffElement {
    pub action: OsmChangeAction,
    pub elem_type: OsmElemType,
    pub id: i64,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub node_refs: Vec<i64>,
    pub tags: Vec<(String, String)>,
}

/// Summary statistics from parsing an `.osc` / `.osc.gz` diff.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct OsmDiffStats {
    pub nodes_seen: usize,
    pub ways_seen: usize,
    pub creates: usize,
    pub modifies: usize,
    pub deletes: usize,
    pub entities_upserted: usize,
    pub addresses_upserted: usize,
    pub tombstones: usize,
}

/// Normalized geocoder delta extracted from an OSM `.osc` / `.osc.gz` changefile.
#[derive(Clone, Debug, Default)]
pub struct OsmDiffDelta {
    /// Upserted POIs, streets, and places keyed by stable `source_id` (`osm:node:<id>` / `osm:way:<id>`).
    pub entities: Vec<RawEntity>,
    /// Upserted rooftop addresses paired with their originating OSM `source_id`.
    pub addresses: Vec<(String, RawAddress)>,
    /// Stable `source_id`s deleted (or stripped of geocodable tags) to suppress from base shards & delta.
    pub deletes: Vec<String>,
    /// Parse & conversion counters.
    pub stats: OsmDiffStats,
}

/// Parse official OSM `state.txt` contents (`sequenceNumber=...`, `timestamp=...`).
pub fn parse_replication_state_txt(text: &str, source_url: &str) -> Result<OsmReplicationState> {
    let mut seq: Option<u64> = None;
    let mut ts = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "sequenceNumber" => {
                    seq = Some(
                        v.trim()
                            .parse::<u64>()
                            .with_context(|| format!("invalid sequenceNumber {v:?}"))?,
                    );
                }
                "timestamp" => {
                    ts = v.trim().replace("\\:", ":");
                }
                _ => {}
            }
        }
    }
    let sequence = seq.context("missing sequenceNumber in OSM replication state.txt")?;
    Ok(OsmReplicationState {
        sequence,
        timestamp: ts,
        source_url: source_url.trim_end_matches('/').to_string(),
    })
}

/// Convert an OSM replication sequence number (e.g. `6_123_456`) into its canonical 3-level
/// path prefix (`"006/123/456"`), used for `<prefix>.osc.gz` and `<prefix>.state.txt`.
pub fn sequence_to_relpath(sequence: u64) -> String {
    let a = (sequence / 1_000_000) % 1_000;
    let b = (sequence / 1_000) % 1_000;
    let c = sequence % 1_000;
    format!("{a:03}/{b:03}/{c:03}")
}

/// Resolve a shorthand replication source (`"minute"`, `"hour"`, `"day"`) or custom URL to a
/// canonical base URL without trailing slash.
pub fn resolve_replication_base_url(source: &str) -> String {
    match source.trim().to_ascii_lowercase().as_str() {
        "minute" | "minutely" => {
            "https://planet.openstreetmap.org/replication/minute".to_string()
        }
        "hour" | "hourly" => "https://planet.openstreetmap.org/replication/hour".to_string(),
        "day" | "daily" => "https://planet.openstreetmap.org/replication/day".to_string(),
        _ => source.trim().trim_end_matches('/').to_string(),
    }
}

/// Parse an `.osc` or `.osc.gz` file on disk (auto-detecting gzip magic bytes) into a
/// geocoder `OsmDiffDelta`, optionally filtered to `(min_lat, min_lon, max_lat, max_lon)`.
pub fn parse_osc_file(
    path: &Path,
    bbox: Option<(f64, f64, f64, f64)>,
) -> Result<OsmDiffDelta> {
    let mut file =
        File::open(path).with_context(|| format!("opening OSM diff {}", path.display()))?;
    let mut magic = [0u8; 2];
    let n = file.read(&mut magic)?;
    drop(file);

    let file = File::open(path)?;
    if n >= 2 && magic == [0x1f, 0x8b] {
        let dec = GzDecoder::new(BufReader::with_capacity(256 * 1024, file));
        parse_osc_reader(BufReader::with_capacity(256 * 1024, dec), bbox)
    } else {
        parse_osc_reader(BufReader::with_capacity(256 * 1024, file), bbox)
    }
}

/// Parse an uncompressed `.osc` XML stream into a geocoder `OsmDiffDelta`.
pub fn parse_osc_reader<R: BufRead>(
    mut reader: R,
    bbox: Option<(f64, f64, f64, f64)>,
) -> Result<OsmDiffDelta> {
    let mut raw_elements: Vec<OsmDiffElement> = Vec::new();
    let mut node_coords: HashMap<i64, (f64, f64)> = HashMap::new();
    let mut stats = OsmDiffStats::default();

    let mut current_action: Option<OsmChangeAction> = None;
    let mut current_elem: Option<OsmDiffElement> = None;

    let mut buf = String::new();
    let mut tag_acc = String::new();
    let mut in_tag = false;

    while {
        buf.clear();
        reader.read_line(&mut buf)? > 0
    } {
        let bytes = buf.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if !in_tag {
                if let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') {
                    in_tag = true;
                    tag_acc.clear();
                    i += rel + 1;
                } else {
                    break;
                }
            } else if let Some(rel) = bytes[i..].iter().position(|&b| b == b'>') {
                tag_acc.push_str(&buf[i..i + rel]);
                i += rel + 1;
                in_tag = false;
                process_xml_tag(
                    tag_acc.trim(),
                    &mut current_action,
                    &mut current_elem,
                    &mut node_coords,
                    &mut raw_elements,
                    &mut stats,
                );
                tag_acc.clear();
            } else {
                tag_acc.push_str(&buf[i..]);
                break;
            }
        }
    }

    Ok(convert_elements_to_delta(
        raw_elements,
        &node_coords,
        bbox,
        stats,
    ))
}

fn process_xml_tag(
    tag: &str,
    current_action: &mut Option<OsmChangeAction>,
    current_elem: &mut Option<OsmDiffElement>,
    node_coords: &mut HashMap<i64, (f64, f64)>,
    out: &mut Vec<OsmDiffElement>,
    stats: &mut OsmDiffStats,
) {
    if tag.is_empty() || tag.starts_with('?') || tag.starts_with('!') {
        return;
    }

    // Closing tag `</...>`
    if let Some(rest) = tag.strip_prefix('/') {
        let name = rest.split_whitespace().next().unwrap_or("");
        match name {
            "create" | "modify" | "delete" => {
                *current_action = None;
            }
            "node" | "way" => {
                if let Some(elem) = current_elem.take() {
                    finalize_element(elem, node_coords, out, stats);
                }
            }
            _ => {}
        }
        return;
    }

    let self_closing = tag.ends_with('/');
    let body = if self_closing {
        tag[..tag.len() - 1].trim_end()
    } else {
        tag
    };

    let (name, attr_str) = match body.find(|c: char| c.is_ascii_whitespace()) {
        Some(pos) => (&body[..pos], body[pos..].trim_start()),
        None => (body, ""),
    };

    match name {
        "create" if !self_closing => *current_action = Some(OsmChangeAction::Create),
        "modify" if !self_closing => *current_action = Some(OsmChangeAction::Modify),
        "delete" if !self_closing => *current_action = Some(OsmChangeAction::Delete),
        "node" => {
            let Some(action) = *current_action else {
                return;
            };
            let mut id: Option<i64> = None;
            let mut lat: Option<f64> = None;
            let mut lon: Option<f64> = None;
            parse_xml_attrs(attr_str, |k, v| match k {
                "id" => id = v.parse::<i64>().ok(),
                "lat" => lat = v.parse::<f64>().ok(),
                "lon" => lon = v.parse::<f64>().ok(),
                _ => {}
            });
            let Some(id) = id else { return };
            if let (Some(la), Some(lo)) = (lat, lon) {
                if is_valid_lat_lon(la, lo) {
                    node_coords.insert(id, (la, lo));
                }
            }
            let elem = OsmDiffElement {
                action,
                elem_type: OsmElemType::Node,
                id,
                lat,
                lon,
                node_refs: Vec::new(),
                tags: Vec::new(),
            };
            if self_closing {
                finalize_element(elem, node_coords, out, stats);
            } else {
                *current_elem = Some(elem);
            }
        }
        "way" => {
            let Some(action) = *current_action else {
                return;
            };
            let mut id: Option<i64> = None;
            parse_xml_attrs(attr_str, |k, v| {
                if k == "id" {
                    id = v.parse::<i64>().ok();
                }
            });
            let Some(id) = id else { return };
            let elem = OsmDiffElement {
                action,
                elem_type: OsmElemType::Way,
                id,
                lat: None,
                lon: None,
                node_refs: Vec::new(),
                tags: Vec::new(),
            };
            if self_closing {
                finalize_element(elem, node_coords, out, stats);
            } else {
                *current_elem = Some(elem);
            }
        }
        "nd" => {
            if let Some(elem) = current_elem.as_mut() {
                if elem.elem_type == OsmElemType::Way {
                    parse_xml_attrs(attr_str, |k, v| {
                        if k == "ref" {
                            if let Ok(r) = v.parse::<i64>() {
                                elem.node_refs.push(r);
                            }
                        }
                    });
                }
            }
        }
        "tag" => {
            if let Some(elem) = current_elem.as_mut() {
                let mut tk: Option<String> = None;
                let mut tv: Option<String> = None;
                parse_xml_attrs(attr_str, |k, v| match k {
                    "k" => tk = Some(unescape_xml(v)),
                    "v" => tv = Some(unescape_xml(v)),
                    _ => {}
                });
                if let (Some(k), Some(v)) = (tk, tv) {
                    if !k.is_empty() && !v.is_empty() {
                        elem.tags.push((k, v));
                    }
                }
            }
        }
        _ => {}
    }
}

fn finalize_element(
    elem: OsmDiffElement,
    _node_coords: &HashMap<i64, (f64, f64)>,
    out: &mut Vec<OsmDiffElement>,
    stats: &mut OsmDiffStats,
) {
    match elem.elem_type {
        OsmElemType::Node => stats.nodes_seen += 1,
        OsmElemType::Way => stats.ways_seen += 1,
    }
    match elem.action {
        OsmChangeAction::Create => stats.creates += 1,
        OsmChangeAction::Modify => stats.modifies += 1,
        OsmChangeAction::Delete => stats.deletes += 1,
    }
    // Keep deletes (to emit tombstones) and elements with tags (skip bare geometry-only way nodes).
    if elem.action == OsmChangeAction::Delete || !elem.tags.is_empty() {
        out.push(elem);
    }
}

fn parse_xml_attrs<F: FnMut(&str, &str)>(s: &str, mut cb: F) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let k_start = i;
        while i < len && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = &s[k_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            break;
        }
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let quote = bytes[i];
        if quote != b'"' && quote != b'\'' {
            break;
        }
        i += 1;
        let v_start = i;
        while i < len && bytes[i] != quote {
            i += 1;
        }
        let val = &s[v_start..i];
        if i < len {
            i += 1;
        }
        if !key.is_empty() {
            cb(key, val);
        }
    }
}

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos + 1..];
        if let Some(semi) = rest.find(';') {
            let ent = &rest[..semi];
            let decoded = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &rest[semi + 1..];
                continue;
            }
        }
        out.push('&');
    }
    out.push_str(rest);
    out
}

fn in_bbox(lat: f64, lon: f64, bbox: Option<(f64, f64, f64, f64)>) -> bool {
    match bbox {
        None => true,
        Some((min_la, min_lo, max_la, max_lo)) => {
            lat >= min_la && lat <= max_la && lon >= min_lo && lon <= max_lo
        }
    }
}

fn convert_elements_to_delta(
    elements: Vec<OsmDiffElement>,
    node_coords: &HashMap<i64, (f64, f64)>,
    bbox: Option<(f64, f64, f64, f64)>,
    mut stats: OsmDiffStats,
) -> OsmDiffDelta {
    let mut entities: Vec<RawEntity> = Vec::new();
    let mut addresses: Vec<(String, RawAddress)> = Vec::new();
    let mut deletes: Vec<String> = Vec::new();
    let mut seen_deletes: HashSet<String> = HashSet::new();

    for elem in elements {
        let sid = elem.elem_type.source_id(elem.id);
        if elem.action == OsmChangeAction::Delete {
            if seen_deletes.insert(sid.clone()) {
                deletes.push(sid);
            }
            continue;
        }

        // Resolve coordinates (node direct, or way centroid/polyline from diff nodes).
        let (lat, lon, way_coords): (f64, f64, Vec<(f64, f64)>) = match elem.elem_type {
            OsmElemType::Node => match (elem.lat, elem.lon) {
                (Some(la), Some(lo)) if is_valid_lat_lon(la, lo) => (la, lo, Vec::new()),
                _ => continue,
            },
            OsmElemType::Way => {
                let pts: Vec<(f64, f64)> = elem
                    .node_refs
                    .iter()
                    .filter_map(|nid| node_coords.get(nid).copied())
                    .collect();
                if pts.is_empty() {
                    continue;
                }
                let n = pts.len() as f64;
                let la = pts.iter().map(|p| p.0).sum::<f64>() / n;
                let lo = pts.iter().map(|p| p.1).sum::<f64>() / n;
                if !is_valid_lat_lon(la, lo) {
                    continue;
                }
                (la, lo, pts)
            }
        };

        if !in_bbox(lat, lon, bbox) {
            continue;
        }

        let mut name: Option<&str> = None;
        let mut alt_names: Vec<&str> = Vec::new();
        let mut highway: Option<&str> = None;
        let mut place: Option<&str> = None;
        let mut is_landmark = false;
        let mut is_venue = false;
        let mut is_campus = false;
        let mut addr_hn: Option<&str> = None;
        let mut addr_st: Option<&str> = None;
        let mut addr_pc: Option<&str> = None;
        let mut addr_city: Option<&str> = None;

        for (k, v) in &elem.tags {
            match k.as_str() {
                "name" => name = Some(v.as_str()),
                "official_name" | "short_name" | "alt_name" | "loc_name" | "name:en"
                | "int_name" | "ref" => {
                    for part in v.split(';') {
                        let p = part.trim();
                        if !p.is_empty() {
                            alt_names.push(p);
                        }
                    }
                }
                "highway" => highway = Some(v.as_str()),
                "place" => place = Some(v.as_str()),
                "addr:housenumber" => addr_hn = Some(v.as_str()),
                "addr:street" => addr_st = Some(v.as_str()),
                "addr:postcode" => addr_pc = Some(v.as_str()),
                "addr:city" => addr_city = Some(v.as_str()),
                "amenity" => match v.as_str() {
                    "university" | "college" | "school" | "hospital" => is_campus = true,
                    "parking" | "parking_space" | "bench" | "waste_basket" | "recycling"
                    | "toilets" | "bicycle_parking" | "vending_machine" | "post_box" => {}
                    _ => is_venue = true,
                },
                "tourism" | "historic" | "aeroway" => is_landmark = true,
                "railway" if matches!(v.as_str(), "station" | "halt" | "tram_stop" | "subway_entrance") => {
                    is_landmark = true;
                }
                "public_transport" if v == "station" => is_landmark = true,
                "leisure" if matches!(v.as_str(), "park" | "stadium" | "marina" | "golf_course" | "nature_reserve") => {
                    is_landmark = true;
                }
                "shop" | "office" | "healthcare" | "craft" => is_venue = true,
                _ => {}
            }
        }

        // 1. Extract rooftop address (`addr:housenumber` + `addr:street`).
        if let (Some(hn_raw), Some(st_raw)) = (addr_hn, addr_st) {
            let hn = normalize_housenumber(hn_raw);
            let st_norm = normalize_attribute(st_raw);
            if !hn.is_empty() && !st_norm.is_empty() && !is_junk_attribute(&st_norm) {
                addresses.push((
                    sid.clone(),
                    RawAddress {
                        street_norm: st_norm,
                        street_display: st_raw.trim().to_string(),
                        housenumber: hn,
                        city: addr_city.unwrap_or("").trim().to_string(),
                        postcode: addr_pc.unwrap_or("").trim().to_string(),
                        lat,
                        lon,
                    },
                ));
            }
        }

        // 2. Extract named Street / Place / Campus / Landmark / Venue entity.
        let Some(display_name) = name.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let layer_and_pop = if let Some(hw) = highway {
            if matches!(
                hw,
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
                    | "service"
            ) {
                Some((Layer::Street, 0.45))
            } else {
                None
            }
        } else if let Some(pl) = place {
            match pl {
                "city" => Some((Layer::Locality, 0.78)),
                "town" => Some((Layer::Locality, 0.60)),
                "village" | "hamlet" => Some((Layer::Locality, 0.42)),
                "suburb" | "borough" => Some((Layer::Macrohood, 0.50)),
                "neighbourhood" | "quarter" => Some((Layer::Neighbourhood, 0.40)),
                _ => None,
            }
        } else if is_campus {
            Some((Layer::Campus, 0.58))
        } else if is_landmark {
            Some((Layer::Landmark, 0.55))
        } else if is_venue {
            Some((Layer::Venue, 0.42))
        } else {
            None
        };

        let Some((layer, popularity)) = layer_and_pop else {
            continue;
        };

        let mut attrs = Vec::new();
        let primary_norm = normalize_attribute(display_name);
        if !primary_norm.is_empty() && !is_junk_attribute(&primary_norm) {
            if layer == Layer::Street {
                if let Some(nodir) = strip_directional_affix(&primary_norm) {
                    if !is_junk_attribute(&nodir) {
                        attrs.push(nodir);
                    }
                }
            }
            attrs.push(primary_norm);
        }
        for alt in alt_names {
            let n = normalize_attribute(alt);
            if !n.is_empty() && !is_junk_attribute(&n) && n.len() >= 2 {
                attrs.push(n);
            }
        }
        attrs.sort();
        attrs.dedup();
        if attrs.is_empty() {
            continue;
        }

        let geometry = if layer == Layer::Street && way_coords.len() >= 2 {
            Geometry::LineString(LineString::new(
                way_coords
                    .iter()
                    .map(|&(la, lo)| Coord { x: lo, y: la })
                    .collect(),
            ))
        } else {
            Geometry::Point(Point::new(lon, lat))
        };

        entities.push(RawEntity {
            source: Source::Osm,
            layer,
            source_id: sid,
            name: display_name.to_string(),
            shortcode: String::new(),
            lat,
            lon,
            popularity,
            attributes: attrs,
            parents: Vec::new(),
            geometry,
            point_radius_m: layer.default_point_radius_m(),
        });
    }

    stats.entities_upserted = entities.len();
    stats.addresses_upserted = addresses.len();
    stats.tombstones = deletes.len();

    OsmDiffDelta {
        entities,
        addresses,
        deletes,
        stats,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn parses_state_txt_and_sequence_relpath() {
        let state = parse_replication_state_txt(
            "#Mon Nov 30 06:00:00 UTC 2026\nsequenceNumber=6123456\ntimestamp=2026-11-30T06\\:00\\:00Z\n",
            "https://planet.openstreetmap.org/replication/minute/",
        )
        .unwrap();
        assert_eq!(state.sequence, 6_123_456);
        assert_eq!(state.timestamp, "2026-11-30T06:00:00Z");
        assert_eq!(sequence_to_relpath(state.sequence), "006/123/456");
        assert_eq!(sequence_to_relpath(42), "000/000/042");
    }

    #[test]
    fn parses_osc_and_osc_gz_creates_modifies_deletes() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<osmChange version="0.6" generator="osmosis">
  <create>
    <node id="1001" lat="37.7750" lon="-122.4190">
      <tag k="addr:housenumber" v="777"/>
      <tag k="addr:street" v="Nova Market Street"/>
      <tag k="addr:postcode" v="94103"/>
      <tag k="addr:city" v="San Francisco"/>
    </node>
    <node id="1002" lat="37.7760" lon="-122.4180">
      <tag k="name" v="Blue Bottle &amp; Roasters"/>
      <tag k="amenity" v="cafe"/>
    </node>
    <node id="2001" lat="37.7750" lon="-122.4200"/>
    <node id="2002" lat="37.7750" lon="-122.4180"/>
    <way id="3001">
      <nd ref="2001"/>
      <nd ref="2002"/>
      <tag k="highway" v="residential"/>
      <tag k="name" v="Nova Market Street"/>
    </way>
  </create>
  <delete>
    <node id="9999" lat="37.70" lon="-122.40"/>
  </delete>
</osmChange>
"#;
        let delta = parse_osc_reader(xml.as_bytes(), None).unwrap();
        assert_eq!(delta.stats.creates, 5);
        assert_eq!(delta.stats.deletes, 1);
        assert_eq!(delta.addresses.len(), 1);
        assert_eq!(delta.addresses[0].1.housenumber, "777");
        assert_eq!(delta.addresses[0].1.street_norm, "nova market st");
        assert_eq!(delta.entities.len(), 2);
        assert!(delta.entities.iter().any(|e| e.name == "Blue Bottle & Roasters"));
        assert!(delta.entities.iter().any(|e| e.layer == Layer::Street && e.name == "Nova Market Street"));
        assert_eq!(delta.deletes, vec!["osm:node:9999".to_string()]);

        // Verify transparent `.osc.gz` decompression round-trip
        let tmp = std::env::temp_dir().join(format!("texspace_test_{}.osc.gz", std::process::id()));
        {
            let mut enc = GzEncoder::new(File::create(&tmp).unwrap(), Compression::fast());
            enc.write_all(xml.as_bytes()).unwrap();
            enc.finish().unwrap();
        }
        let gz_delta = parse_osc_file(&tmp, None).unwrap();
        assert_eq!(gz_delta.addresses.len(), 1);
        assert_eq!(gz_delta.entities.len(), 2);
        assert_eq!(gz_delta.deletes.len(), 1);
        let _ = std::fs::remove_file(&tmp);
    }
}
