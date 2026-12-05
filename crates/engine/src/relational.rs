use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use texspace_ingest::{Layer, Source};
use texspace_spatial::haversine_meters;
use texspace_text::{is_stopword, normalize_attribute, phonetic_match};

use crate::{QueryOptions, ReverseOptions, TexspaceEngine};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CardinalDirection {
    North,
    Northeast,
    East,
    Southeast,
    South,
    Southwest,
    West,
    Northwest,
}

impl CardinalDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::North => "north",
            Self::Northeast => "northeast",
            Self::East => "east",
            Self::Southeast => "southeast",
            Self::South => "south",
            Self::Southwest => "southwest",
            Self::West => "west",
            Self::Northwest => "northwest",
        }
    }

    pub fn target_bearing_deg(self) -> f64 {
        match self {
            Self::North => 0.0,
            Self::Northeast => 45.0,
            Self::East => 90.0,
            Self::Southeast => 135.0,
            Self::South => 180.0,
            Self::Southwest => 225.0,
            Self::West => 270.0,
            Self::Northwest => 315.0,
        }
    }
}

impl FromStr for CardinalDirection {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "n" | "north" | "northern" => Ok(Self::North),
            "ne" | "northeast" | "north-east" => Ok(Self::Northeast),
            "e" | "east" | "eastern" => Ok(Self::East),
            "se" | "southeast" | "south-east" => Ok(Self::Southeast),
            "s" | "south" | "southern" => Ok(Self::South),
            "sw" | "southwest" | "south-west" => Ok(Self::Southwest),
            "w" | "west" | "western" => Ok(Self::West),
            "nw" | "northwest" | "north-west" => Ok(Self::Northwest),
            other => bail!(
                "unknown direction '{other}' (expected: north, northeast, east, southeast, south, southwest, west, northwest)"
            ),
        }
    }
}

/// Relational spatial proximity & directional query (TEXSPACE paper Section 7).
/// Supports both explicit parameters (`what`, `anchor_query`/`anchor_point`, `radius_m`, `direction`)
/// and parsed natural language (`"hospitals within 2km of SFO"`, `"200m north of Market and Castro"`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NearbyQuery {
    /// Optional place/category/brand filter (e.g. `"hospitals"`, `"coffee"`, `"parks"`, `"schools"`).
    /// When `None`, returns notable places or a projected directional offset point.
    #[serde(default)]
    pub what: Option<String>,
    /// Textual anchor resolved through TEXSPACE (e.g. `"SFO"`, `"4865 Mission St, SF"`, `"Market and Castro, SF"`).
    #[serde(default)]
    pub anchor_query: Option<String>,
    /// Explicit coordinate anchor `(lat, lon)` (bypasses text resolution when set).
    #[serde(default)]
    pub anchor_point: Option<(f64, f64)>,
    /// Search radius in meters (default 2,000m, clamped 25m..=50,000m).
    #[serde(default = "default_radius_m")]
    pub radius_m: f64,
    /// Optional directional bearing cone filter (`±55°`) or offset bearing.
    #[serde(default)]
    pub direction: Option<CardinalDirection>,
    /// Optional exact distance offset in meters for pure directional offset queries (`"200m north of ..."`).
    #[serde(default)]
    pub offset_m: Option<f64>,
    #[serde(default = "default_nearby_limit")]
    pub limit: usize,
    #[serde(default)]
    pub focus_point: Option<(f64, f64)>,
}

fn default_radius_m() -> f64 {
    2_000.0
}

fn default_nearby_limit() -> usize {
    10
}

impl Default for NearbyQuery {
    fn default() -> Self {
        Self {
            what: None,
            anchor_query: None,
            anchor_point: None,
            radius_m: default_radius_m(),
            direction: None,
            offset_m: None,
            limit: default_nearby_limit(),
            focus_point: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NearbyAnchor {
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    pub confidence: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NearbyResult {
    pub entity_id: i64,
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub distance_m: f64,
    pub bearing_deg: f64,
    pub compass: String,
    pub score: f64,
    pub match_level: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NearbyResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub what: Option<String>,
    pub anchor: Option<NearbyAnchor>,
    pub radius_m: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<CardinalDirection>,
    pub results: Vec<NearbyResult>,
    pub total_ms: f64,
}

/// Parse a natural-language relational spatial query into a `NearbyQuery`:
///   - `"hospitals within 2km of SFO"`
///   - `"parks within 500m north of Golden Gate Bridge"`
///   - `"200m north of Market and Castro, San Francisco"`
///   - `"coffee near 4865 Mission St, San Francisco"`
///   - `"schools east of Pearl Harbor"`
pub fn parse_relational_query(raw: &str) -> Option<NearbyQuery> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() < 3 {
        return None;
    }
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();

    // Pattern 1: `<what>? within <dist> <dir>? of <anchor>`
    if let Some(w_idx) = lower.iter().position(|w| w == "within") {
        if let Some(of_rel) = lower[w_idx + 1..].iter().position(|w| w == "of") {
            let of_idx = w_idx + 1 + of_rel;
            let between = &lower[w_idx + 1..of_idx];
            let anchor = words[of_idx + 1..].join(" ");
            if !anchor.is_empty() && !between.is_empty() {
                let (dist_m, consumed) = parse_distance_prefix(between)?;
                let dir = if consumed < between.len() {
                    CardinalDirection::from_str(&between[consumed]).ok()
                } else {
                    None
                };
                let what_raw = words[..w_idx].join(" ");
                let what = if what_raw.trim().is_empty() {
                    None
                } else {
                    Some(what_raw)
                };
                return Some(NearbyQuery {
                    what,
                    anchor_query: Some(anchor),
                    radius_m: dist_m.clamp(50.0, 50_000.0),
                    direction: dir,
                    ..NearbyQuery::default()
                });
            }
        }
    }

    // Pattern 2: `<what>? <dist> <dir> of <anchor>` (e.g. `"200m north of Market and Castro, SF"`)
    if let Some(of_idx) = lower.iter().position(|w| w == "of") {
        if of_idx >= 1 && of_idx + 1 < words.len() {
            if let Ok(dir) = CardinalDirection::from_str(&lower[of_idx - 1]) {
                let anchor = words[of_idx + 1..].join(" ");
                let prefix = &lower[..of_idx - 1];
                // Check if prefix ends with a distance expression (`"200m"`, `"2 km"`, `"0.5 miles"`).
                if let Some((dist_m, dist_start)) = parse_distance_suffix(prefix) {
                    let what_raw = words[..dist_start].join(" ");
                    let what = if what_raw.trim().is_empty() {
                        None
                    } else {
                        Some(what_raw)
                    };
                    let offset_m = if what.is_none() { Some(dist_m) } else { None };
                    return Some(NearbyQuery {
                        what,
                        anchor_query: Some(anchor),
                        radius_m: dist_m.max(250.0).clamp(50.0, 50_000.0),
                        direction: Some(dir),
                        offset_m,
                        ..NearbyQuery::default()
                    });
                } else if !prefix.is_empty() {
                    // Pattern 3: `<what> <dir> of <anchor>` (e.g. `"hospitals north of SFO"`)
                    let what = words[..of_idx - 1].join(" ");
                    return Some(NearbyQuery {
                        what: Some(what),
                        anchor_query: Some(anchor),
                        radius_m: 2_500.0,
                        direction: Some(dir),
                        ..NearbyQuery::default()
                    });
                }
            }
        }
    }

    // Pattern 4: `<what> near|around|close to|by <anchor>`
    for (idx, w) in lower.iter().enumerate() {
        if idx >= 1 && idx + 1 < words.len() {
            if matches!(w.as_str(), "near" | "around") {
                let what = words[..idx].join(" ");
                let anchor = words[idx + 1..].join(" ");
                return Some(NearbyQuery {
                    what: Some(what),
                    anchor_query: Some(anchor),
                    radius_m: 2_000.0,
                    ..NearbyQuery::default()
                });
            }
            if w == "close" && lower.get(idx + 1).map(String::as_str) == Some("to") && idx + 2 < words.len() {
                let what = words[..idx].join(" ");
                let anchor = words[idx + 2..].join(" ");
                return Some(NearbyQuery {
                    what: Some(what),
                    anchor_query: Some(anchor),
                    radius_m: 2_000.0,
                    ..NearbyQuery::default()
                });
            }
        }
    }

    // Pattern 5: `<category> in <anchor>` (e.g. `"parks in San Francisco"`, `"museums in Madrid"`),
    // restricted to recognized POI/facility category phrases so ordinary addresses/place names aren't hijacked.
    for (idx, w) in lower.iter().enumerate() {
        if idx >= 1 && idx + 1 < words.len() && w == "in" {
            let what_words = &lower[..idx];
            let is_known_cat = what_words.iter().any(|t| {
                matches!(
                    t.as_str(),
                    "park" | "parks" | "museum" | "museums" | "library" | "libraries"
                        | "station" | "stations" | "hospital" | "hospitals" | "clinic" | "clinics"
                        | "school" | "schools" | "university" | "universities" | "college" | "colleges"
                        | "hotel" | "hotels" | "coffee" | "cafe" | "cafes" | "pharmacy" | "pharmacies"
                        | "warehouse" | "warehouses" | "charger" | "chargers" | "airport" | "airports"
                        | "restaurant" | "restaurants" | "store" | "stores" | "depot" | "depots"
                )
            });
            if is_known_cat {
                let what = words[..idx].join(" ");
                let anchor = words[idx + 1..].join(" ");
                return Some(NearbyQuery {
                    what: Some(what),
                    anchor_query: Some(anchor),
                    radius_m: 4_000.0,
                    ..NearbyQuery::default()
                });
            }
        }
    }

    None
}

/// Execute a relational proximity / directional query across base shards AND private overlays.
pub fn execute_nearby(engine: &TexspaceEngine, req: &NearbyQuery) -> Result<NearbyResponse> {
    let t0 = Instant::now();
    let limit = if req.limit == 0 { 10 } else { req.limit.min(100) };
    let radius_m = if req.radius_m <= 0.0 {
        2_000.0
    } else {
        req.radius_m.clamp(25.0, 50_000.0)
    };

    // 1. Resolve anchor point (explicit coordinate OR TEXSPACE text resolution).
    let anchor = if let Some((lat, lon)) = req.anchor_point {
        NearbyAnchor {
            label: format!("{lat:.6}, {lon:.6}"),
            lat,
            lon,
            layer: "point".to_string(),
            confidence: 1.0,
        }
    } else if let Some(aq) = req.anchor_query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let qopts = QueryOptions {
            limit: 3,
            focus_point: req.focus_point,
            ..QueryOptions::default()
        };
        let aresp = engine.query(aq, &qopts)?;
        let Some(top) = aresp.results.into_iter().next() else {
            return Ok(NearbyResponse {
                what: req.what.clone(),
                anchor: None,
                radius_m,
                direction: req.direction,
                results: Vec::new(),
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            });
        };
        NearbyAnchor {
            label: top.label,
            lat: top.lat,
            lon: top.lon,
            layer: top.layer.as_str().to_string(),
            confidence: top.confidence,
        }
    } else {
        return Ok(NearbyResponse {
            what: req.what.clone(),
            anchor: None,
            radius_m,
            direction: req.direction,
            results: Vec::new(),
            total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        });
    };

    let mut results: Vec<NearbyResult> = Vec::new();

    // 2. Pure directional offset query (e.g. `"200m north of Market and Castro, SF"`):
    //    Project exact coordinate `(tlat, tlon)` and reverse-geocode it for crisp address/street context.
    if let (Some(off_m), Some(dir)) = (req.offset_m, req.direction) {
        let brg = dir.target_bearing_deg();
        let (tlat, tlon) = destination_point(anchor.lat, anchor.lon, off_m, brg);
        let rev_label = engine
            .reverse(
                tlat,
                tlon,
                &ReverseOptions {
                    limit: 1,
                    max_radius_m: 150.0,
                },
            )
            .ok()
            .and_then(|r| r.results.into_iter().next())
            .map(|r| format!("{}m {} of {} (near {})", off_m.round() as i64, dir.as_str(), anchor.label, r.label))
            .unwrap_or_else(|| format!("{}m {} of {}", off_m.round() as i64, dir.as_str(), anchor.label));
        results.push(NearbyResult {
            entity_id: 0,
            source: Source::Osm,
            layer: Layer::Address,
            source_id: format!("offset:{:.5}:{:.5}", tlat, tlon),
            name: format!("{}m {} of anchor", off_m.round() as i64, dir.as_str()),
            label: rev_label,
            lat: tlat,
            lon: tlon,
            distance_m: (off_m * 10.0).round() / 10.0,
            bearing_deg: brg,
            compass: compass_label(brg).to_string(),
            score: 10.0,
            match_level: "directional_offset".to_string(),
        });
    }

    // 3. Spatial S2/BBox candidate scan across all intersecting base shards + private overlays.
    let dlat = (radius_m / 111_132.0).max(0.002);
    let dlon = dlat / anchor.lat.to_radians().cos().abs().max(0.2);
    let min_lat = anchor.lat - dlat;
    let max_lat = anchor.lat + dlat;
    let min_lon = anchor.lon - dlon;
    let max_lon = anchor.lon + dlon;

    let what_clean = req
        .what
        .as_deref()
        .map(normalize_attribute)
        .filter(|s| !s.is_empty());
    let keywords = what_clean
        .as_deref()
        .map(build_what_matcher);
    let include_streets = what_clean.as_deref().is_some_and(|w| {
        w.split_whitespace().any(|tok| {
            matches!(
                tok,
                "street"
                    | "streets"
                    | "st"
                    | "road"
                    | "roads"
                    | "rd"
                    | "ave"
                    | "avenue"
                    | "blvd"
                    | "boulevard"
                    | "hwy"
                    | "highway"
            )
        })
    });

    let layers: Vec<Layer> = if include_streets {
        vec![Layer::Campus, Layer::Landmark, Layer::Venue, Layer::Street]
    } else {
        vec![Layer::Campus, Layer::Landmark, Layer::Venue]
    };

    let anchor_norm = normalize_attribute(&anchor.label);
    let anchor_lat = anchor.lat;
    let anchor_lon = anchor.lon;
    let direction = req.direction;

    let fetched = engine.collect_from_bbox_readers(
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        |reader, ov_name| {
            let locals = reader.fetch_local_entities_in_bbox(
                &layers,
                min_lat,
                min_lon,
                max_lat,
                max_lon,
                2_000,
            )?;
            let mut local_hits = Vec::new();
            for ent in locals {
                let dist_m = haversine_meters(anchor_lat, anchor_lon, ent.lat, ent.lon);
                if dist_m > radius_m {
                    continue;
                }
                let ent_norm = normalize_attribute(&ent.name);
                if dist_m < 8.0 && anchor_norm.contains(&ent_norm) {
                    continue;
                }
                let brg = bearing_deg(anchor_lat, anchor_lon, ent.lat, ent.lon);
                if let Some(dir) = direction {
                    if dist_m > 5.0 && angular_diff_deg(brg, dir.target_bearing_deg()) > 55.0 {
                        continue;
                    }
                }
                let text_rel = match &keywords {
                    Some(matcher) => {
                        let s = score_what_match(&ent_norm, matcher);
                        if s <= 0.0 {
                            continue;
                        }
                        s
                    }
                    None => 1.0,
                };
                let prox = 1.0 / (1.0 + dist_m / (radius_m * 0.35).max(150.0));
                let layer_w = match ent.layer {
                    Layer::Campus | Layer::Landmark => 0.45,
                    Layer::Venue => 0.30,
                    _ => 0.15,
                };
                let ov_bonus = if ov_name.is_some() { 0.35 } else { 0.0 };
                let score = text_rel * 4.5 + prox * 3.0 + ent.popularity * 0.9 + layer_w + ov_bonus;
                let source_id = match ov_name {
                    Some(on) => format!("overlay:{on}:{}", ent.source_id),
                    None => ent.source_id,
                };
                let ml = if ent.layer == Layer::Street {
                    "street"
                } else {
                    "poi"
                };
                local_hits.push(NearbyResult {
                    entity_id: ent.entity_id,
                    source: ent.source,
                    layer: ent.layer,
                    source_id,
                    name: ent.name.clone(),
                    label: ent.name,
                    lat: ent.lat,
                    lon: ent.lon,
                    distance_m: (dist_m * 10.0).round() / 10.0,
                    bearing_deg: (brg * 10.0).round() / 10.0,
                    compass: compass_label(brg).to_string(),
                    score,
                    match_level: ml.to_string(),
                });
            }
            Ok(local_hits)
        },
    )?;

    results.extend(fetched);
    results.sort_unstable_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.distance_m.total_cmp(&b.distance_m))
    });

    // Deduplicate identical names within 80m.
    let mut deduped: Vec<NearbyResult> = Vec::with_capacity(limit);
    for cand in results {
        let dup = deduped.iter().any(|ex| {
            ex.source_id == cand.source_id
                || (ex.name.eq_ignore_ascii_case(&cand.name)
                    && haversine_meters(ex.lat, ex.lon, cand.lat, cand.lon) < 80.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }

    Ok(NearbyResponse {
        what: req.what.clone(),
        anchor: Some(anchor),
        radius_m,
        direction: req.direction,
        results: deduped,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Convert a `NearbyResponse` into a GeoJSON FeatureCollection.
pub fn to_pelias_nearby_geojson(resp: &NearbyResponse) -> serde_json::Value {
    let features: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [r.lon, r.lat]
                },
                "properties": {
                    "id": r.source_id,
                    "layer": r.layer.as_str(),
                    "source": r.source.as_str(),
                    "name": r.name,
                    "label": r.label,
                    "match_level": r.match_level,
                    "distance_m": r.distance_m,
                    "bearing_deg": r.bearing_deg,
                    "compass": r.compass,
                    "score": r.score,
                }
            })
        })
        .collect();
    serde_json::json!({
        "geocoding": {
            "version": "0.2",
            "engine": { "name": "texspace", "version": "0.1.0" },
            "query": {
                "what": resp.what,
                "radius_m": resp.radius_m,
                "direction": resp.direction.map(|d| d.as_str()),
            },
            "anchor": resp.anchor,
            "total_ms": resp.total_ms,
        },
        "type": "FeatureCollection",
        "features": features,
    })
}

/// Convert a `NearbyResponse` into compact, token-efficient agent JSON.
pub fn to_compact_nearby_json(resp: &NearbyResponse) -> serde_json::Value {
    let results: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            serde_json::json!({
                "name": r.name,
                "label": r.label,
                "lat": (r.lat * 1e6).round() / 1e6,
                "lon": (r.lon * 1e6).round() / 1e6,
                "layer": r.layer.as_str(),
                "match_level": r.match_level,
                "distance_m": r.distance_m,
                "compass": r.compass,
            })
        })
        .collect();
    serde_json::json!({
        "what": resp.what,
        "anchor": resp.anchor,
        "radius_m": resp.radius_m,
        "direction": resp.direction.map(|d| d.as_str()),
        "ms": (resp.total_ms * 100.0).round() / 100.0,
        "count": results.len(),
        "results": results,
    })
}

struct WhatMatcher {
    raw_phrase: String,
    literal_tokens: Vec<String>,
    synonyms: Vec<&'static str>,
}

fn build_what_matcher(what_norm: &str) -> WhatMatcher {
    let literal_tokens: Vec<String> = what_norm
        .split_whitespace()
        .filter(|t| !is_stopword(t) && t.len() >= 2)
        .map(singularize)
        .collect();
    let mut synonyms: Vec<&'static str> = Vec::new();
    for tok in &literal_tokens {
        match tok.as_str() {
            "hospital" => synonyms.extend_from_slice(&[
                "hospital",
                "medical center",
                "medical",
                "emergency room",
                "emergency center",
                "health center",
                "kaiser",
            ]),
            "clinic" => synonyms.extend_from_slice(&[
                "clinic",
                "medical",
                "urgent care",
                "health",
                "hospital",
            ]),
            "school" => synonyms.extend_from_slice(&[
                "school",
                "elementary",
                "middle",
                "high",
                "academy",
                "charter",
                "prep",
                "college",
                "university",
            ]),
            "coffee" | "cafe" => synonyms.extend_from_slice(&[
                "coffee",
                "cafe",
                "espresso",
                "roaster",
                "starbucks",
                "peets",
                "philz",
                "blue bottle",
                "bakery",
                "tea",
            ]),
            "park" => synonyms.extend_from_slice(&[
                "park",
                "playground",
                "garden",
                "plaza",
                "recreation",
                "beach",
                "reserve",
            ]),
            "restaurant" | "food" | "dining" => synonyms.extend_from_slice(&[
                "restaurant",
                "cafe",
                "bistro",
                "kitchen",
                "grill",
                "taqueria",
                "sushi",
                "pizza",
                "diner",
                "bakery",
            ]),
            "hotel" | "lodging" => {
                synonyms.extend_from_slice(&["hotel", "inn", "resort", "lodge", "motel", "suites"])
            }
            "airport" => synonyms.extend_from_slice(&["airport", "airfield", "terminal"]),
            "pharmacy" => {
                synonyms.extend_from_slice(&["pharmacy", "drug", "cvs", "walgreens", "apothecary"])
            }
            "library" => synonyms.extend_from_slice(&["library"]),
            "bank" => synonyms.extend_from_slice(&["bank", "credit union", "atm"]),
            "grocery" | "supermarket" | "market" => synonyms.extend_from_slice(&[
                "market",
                "grocery",
                "supermarket",
                "foods",
                "safeway",
                "trader joe",
                "whole foods",
                "foodland",
            ]),
            "warehouse" | "depot" => {
                synonyms.extend_from_slice(&["warehouse", "depot", "hub", "fulfillment", "logistics"])
            }
            _ => {}
        }
    }
    synonyms.sort_unstable();
    synonyms.dedup();
    WhatMatcher {
        raw_phrase: what_norm.to_string(),
        literal_tokens,
        synonyms,
    }
}

fn score_what_match(ent_norm: &str, m: &WhatMatcher) -> f64 {
    if !m.raw_phrase.is_empty() && ent_norm.contains(&m.raw_phrase) {
        return 1.0;
    }
    let ent_toks: Vec<String> = ent_norm.split_whitespace().map(singularize).collect();
    if !m.literal_tokens.is_empty() {
        let mut lit_hits = 0usize;
        for lt in &m.literal_tokens {
            let matched = ent_toks.iter().any(|et| {
                et == lt
                    || (lt.len() >= 4 && et.starts_with(lt.as_str()))
                    || (lt.len() >= 5 && et.len() >= 5 && phonetic_match(lt, et))
            });
            if matched {
                lit_hits += 1;
            }
        }
        if lit_hits == m.literal_tokens.len() {
            return 0.96;
        }
        if lit_hits > 0 && m.synonyms.is_empty() {
            return 0.72 * (lit_hits as f64 / m.literal_tokens.len() as f64);
        }
    }
    for &syn in &m.synonyms {
        if ent_norm.contains(syn) {
            return 0.85;
        }
    }
    0.0
}

fn singularize(tok: &str) -> String {
    if tok.len() >= 5 && tok.ends_with("ies") {
        format!("{}y", &tok[..tok.len() - 3])
    } else if tok.len() >= 4 && tok.ends_with('s') && !tok.ends_with("ss") {
        tok[..tok.len() - 1].to_string()
    } else {
        tok.to_string()
    }
}

fn parse_distance_prefix(words: &[String]) -> Option<(f64, usize)> {
    let first = words.first()?;
    if let Some(m) = parse_attached_distance(first) {
        return Some((m, 1));
    }
    let val: f64 = first.parse().ok()?;
    let unit = words.get(1)?;
    let mult = unit_to_meters(unit)?;
    Some((val * mult, 2))
}

fn parse_distance_suffix(words: &[String]) -> Option<(f64, usize)> {
    let len = words.len();
    if len == 0 {
        return None;
    }
    if let Some(m) = parse_attached_distance(&words[len - 1]) {
        return Some((m, len - 1));
    }
    if len >= 2 {
        if let (Ok(val), Some(mult)) = (words[len - 2].parse::<f64>(), unit_to_meters(&words[len - 1]))
        {
            return Some((val * mult, len - 2));
        }
    }
    None
}

fn parse_attached_distance(tok: &str) -> Option<f64> {
    let split_idx = tok
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .filter(|&i| i > 0)?;
    let val: f64 = tok[..split_idx].parse().ok()?;
    let mult = unit_to_meters(&tok[split_idx..])?;
    Some(val * mult)
}

fn unit_to_meters(unit: &str) -> Option<f64> {
    match unit.trim_matches(|c: char| c == ',' || c == '.') {
        "m" | "meter" | "meters" | "metre" | "metres" => Some(1.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" | "k" => Some(1000.0),
        "mi" | "mile" | "miles" => Some(1609.344),
        "ft" | "foot" | "feet" => Some(0.3048),
        "yd" | "yard" | "yards" => Some(0.9144),
        "block" | "blocks" => Some(120.0),
        _ => None,
    }
}

/// Forward azimuth bearing in degrees clockwise from true North (`0.0..360.0`).
pub fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlam = (lon2 - lon1).to_radians();
    let y = dlam.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlam.cos();
    (y.atan2(x).to_degrees() + 360.0) % 360.0
}

/// Shortest angular difference in degrees (`0.0..=180.0`).
pub fn angular_diff_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).abs() % 360.0;
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

/// Project a point `(lat, lon)` along `bearing_deg` by `distance_m` meters on a spherical Earth.
pub fn destination_point(lat: f64, lon: f64, distance_m: f64, bearing_deg: f64) -> (f64, f64) {
    const EARTH_R: f64 = 6_371_008.8;
    let delta = distance_m / EARTH_R;
    let theta = bearing_deg.to_radians();
    let phi1 = lat.to_radians();
    let lam1 = lon.to_radians();

    let sin_phi2 = phi1.sin() * delta.cos() + phi1.cos() * delta.sin() * theta.cos();
    let phi2 = sin_phi2.clamp(-1.0, 1.0).asin();
    let y = theta.sin() * delta.sin() * phi1.cos();
    let x = delta.cos() - phi1.sin() * phi2.sin();
    let lam2 = lam1 + y.atan2(x);
    (phi2.to_degrees(), lam2.to_degrees())
}

pub fn compass_label(deg: f64) -> &'static str {
    let idx = (((deg + 22.5) % 360.0) / 45.0) as usize;
    match idx {
        0 => "N",
        1 => "NE",
        2 => "E",
        3 => "SE",
        4 => "S",
        5 => "SW",
        6 => "W",
        _ => "NW",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proximity_and_directional_queries() {
        let q1 = parse_relational_query("hospitals within 2km of SFO").unwrap();
        assert_eq!(q1.what.as_deref(), Some("hospitals"));
        assert_eq!(q1.anchor_query.as_deref(), Some("SFO"));
        assert!((q1.radius_m - 2000.0).abs() < 1e-6);
        assert_eq!(q1.direction, None);

        let q2 = parse_relational_query("200m north of Market and Castro, San Francisco").unwrap();
        assert_eq!(q2.what, None);
        assert_eq!(q2.offset_m, Some(200.0));
        assert_eq!(q2.direction, Some(CardinalDirection::North));
        assert_eq!(
            q2.anchor_query.as_deref(),
            Some("Market and Castro, San Francisco")
        );

        let q3 = parse_relational_query("coffee near 4865 Mission St, San Francisco").unwrap();
        assert_eq!(q3.what.as_deref(), Some("coffee"));
        assert_eq!(
            q3.anchor_query.as_deref(),
            Some("4865 Mission St, San Francisco")
        );

        let q4 = parse_relational_query("parks within 1.5 miles east of Golden Gate Park").unwrap();
        assert_eq!(q4.what.as_deref(), Some("parks"));
        assert!((q4.radius_m - 2414.016).abs() < 1.0);
        assert_eq!(q4.direction, Some(CardinalDirection::East));
    }
}
