//! Sans-I/O serverless nearby & relational spatial search (`step_nearby`).
//!
//! Supports both:
//! 1. **Coordinate-anchored nearby search**: `(lat, lon, radius_m, category/query)` scanning
//!    S2 Hilbert `ENTS` blocks across planet shard(s) AND any mounted private `TXGO` / in-memory overlays.
//! 2. **Relational natural-language queries**: e.g. `"stations within 2km of 10 Downing Street, London"`,
//!    `"warehouses near 4865 Mission St, San Francisco"`, `"parks within 1.5 mi of SFO"` —
//!    resolves the anchor via `step_search`, then executes the S2 Hilbert radius scan in parallel!

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use texspace_spatial::{cover_point, haversine_meters};
use texspace_text::{normalize_attribute, tokenize};

use super::admin::{
    backfill_unambiguous_shard_country, format_address_label, resolve_txg_admin_for_entity,
};
use super::cache::TxgCache;
use super::helpers::{collect_s2_fences_for_cells, push_unique_fence};
use super::rank::SOURCE_OVERTURE;
use super::router::pick_shard_for_point;
use super::search::step_search;
use super::types::*;
use crate::codec::{NO_ADMIN, s2_cell_l30};
use crate::format::{EntFence, ShardRoot, TxgEntity};
use crate::overlay::collect_overlay_sites_in_radius;
use crate::v4::{
    POI_CAT_AIRPORT, POI_CAT_BANK, POI_CAT_CIVIC, POI_CAT_COFFEE, POI_CAT_GROCERY,
    POI_CAT_HOSPITAL, POI_CAT_HOTEL, POI_CAT_LIBRARY, POI_CAT_MUSEUM, POI_CAT_PARK,
    POI_CAT_PHARMACY, POI_CAT_RESTAURANT, POI_CAT_SCHOOL, POI_CAT_STADIUM, POI_CAT_TRANSIT,
    PoiFence,
};

fn default_nearby_radius() -> f64 {
    2_000.0
}
fn default_nearby_limit() -> usize {
    10
}
fn default_true() -> bool {
    true
}

/// Request specification for [`step_nearby`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgNearbyRequest {
    /// Optional filter term (e.g. `"stations"`, `"warehouse"`, `"park"`) OR full natural-language
    /// relational query when `lat`/`lon` are omitted (e.g. `"stations within 2km of 10 Downing Street, London"`).
    #[serde(default)]
    pub query: Option<String>,
    /// Optional explicit category filter (e.g. `"warehouse"`, `"charger"`, `"hospital"`, `"station"`).
    #[serde(default)]
    pub category: Option<String>,
    /// Optional explicit anchor latitude (when omitted, parsed from `query`).
    #[serde(default)]
    pub lat: Option<f64>,
    /// Optional explicit anchor longitude (when omitted, parsed from `query`).
    #[serde(default)]
    pub lon: Option<f64>,
    /// Search radius in meters (default `2000.0`, clamped to `[50, 50_000]`).
    #[serde(default = "default_nearby_radius")]
    pub radius_m: f64,
    /// Maximum hits to return (default `10`).
    #[serde(default = "default_nearby_limit")]
    pub limit: usize,
    /// Include public planet POIs / landmarks / campuses / venues from TXG shards (default `true`).
    #[serde(default = "default_true")]
    pub include_planet: bool,
    /// Include mounted static `TXGO` and in-memory private overlays (default `true`).
    #[serde(default = "default_true")]
    pub include_overlays: bool,
    /// Optional focus latitude used when resolving a textual anchor.
    #[serde(default)]
    pub focus_lat: Option<f64>,
    /// Optional focus longitude used when resolving a textual anchor.
    #[serde(default)]
    pub focus_lon: Option<f64>,
    /// Optional cardinal directional cone (`"north"`, `"east"`, `"southwest"`, etc., ±55°).
    #[serde(default)]
    pub direction: Option<String>,
}

impl Default for TxgNearbyRequest {
    fn default() -> Self {
        Self {
            query: None,
            category: None,
            lat: None,
            lon: None,
            radius_m: default_nearby_radius(),
            limit: default_nearby_limit(),
            include_planet: true,
            include_overlays: true,
            focus_lat: None,
            focus_lon: None,
            direction: None,
        }
    }
}

/// One nearby hit returned by [`step_nearby`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgNearbyHit {
    pub label: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub distance_m: f64,
    pub bearing_deg: f64,
    pub shard_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<JsonValue>,
}

/// Response returned by [`step_nearby`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgNearbyResponse {
    pub anchor_lat: f64,
    pub anchor_lon: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_label: Option<String>,
    pub radius_m: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    pub count: usize,
    pub results: Vec<TxgNearbyHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedNearbyQuery {
    pub what: Option<String>,
    pub radius_m: Option<f64>,
    pub direction: Option<&'static str>,
    pub anchor: String,
}

fn parse_cardinal_direction(word: &str) -> Option<(&'static str, f64)> {
    match word.trim().to_ascii_lowercase().as_str() {
        "n" | "north" | "northern" => Some(("north", 0.0)),
        "ne" | "northeast" | "north-east" => Some(("northeast", 45.0)),
        "e" | "east" | "eastern" => Some(("east", 90.0)),
        "se" | "southeast" | "south-east" => Some(("southeast", 135.0)),
        "s" | "south" | "southern" => Some(("south", 180.0)),
        "sw" | "southwest" | "south-west" => Some(("southwest", 225.0)),
        "w" | "west" | "western" => Some(("west", 270.0)),
        "nw" | "northwest" | "north-west" => Some(("northwest", 315.0)),
        _ => None,
    }
}

fn angular_diff_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).abs() % 360.0;
    d.min(360.0 - d)
}

/// Parse natural-language relational nearby queries such as:
/// - `"stations within 2km of 10 Downing Street, London"`
/// - `"stations within 2km north of 10 Downing Street, London"`
/// - `"museums east of Puerta del Sol, Madrid"`
/// - `"warehouses within 5 miles of 4865 Mission St, San Francisco"`
/// - `"hospitals 800m from SFO"`
/// - `"coffee near Golden Gate Bridge"`
/// - `"ev chargers around 2750 Middlefield Rd, Palo Alto"`
pub(crate) fn parse_nearby_query(raw: &str) -> Option<ParsedNearbyQuery> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    // 1. Pattern: `<what?> (within|in|under) <num> <unit> <dir?> (of|from) <anchor>`
    for kw in [" within ", " in ", " under "] {
        if let Some(pos) = lower.find(kw) {
            let before = trimmed[..pos].trim();
            let after = &trimmed[pos + kw.len()..];
            if let Some((rad_m, dir, anchor)) = parse_distance_and_anchor(after) {
                return Some(ParsedNearbyQuery {
                    what: clean_what_phrase(before),
                    radius_m: Some(rad_m),
                    direction: dir,
                    anchor,
                });
            }
        }
    }

    // 2. Pattern: `<what?> <num><unit>? <dir?> (of|from) <anchor>` without "within"
    for sep in [" of ", " from "] {
        if let Some(pos) = lower.find(sep) {
            let left = trimmed[..pos].trim();
            let anchor = trimmed[pos + sep.len()..].trim();
            if !anchor.is_empty() {
                // Check optional trailing cardinal direction right before `of`/`from`
                let (left_no_dir, dir) = {
                    let parts: Vec<&str> = left.split_whitespace().collect();
                    if let Some(&last) = parts.last() {
                        if let Some((dname, _)) = parse_cardinal_direction(last) {
                            let cut = left.len() - last.len();
                            (left[..cut].trim(), Some(dname))
                        } else {
                            (left, None)
                        }
                    } else {
                        (left, None)
                    }
                };
                if let Some((what_prefix, rad_m)) = split_trailing_distance(left_no_dir) {
                    return Some(ParsedNearbyQuery {
                        what: clean_what_phrase(what_prefix),
                        radius_m: Some(rad_m),
                        direction: dir,
                        anchor: anchor.to_string(),
                    });
                }
                if dir.is_some() && !left_no_dir.is_empty() {
                    return Some(ParsedNearbyQuery {
                        what: clean_what_phrase(left_no_dir),
                        radius_m: None,
                        direction: dir,
                        anchor: anchor.to_string(),
                    });
                }
            }
        }
    }

    // 3. Pattern: `<what?> (near|around|close to|next to) <anchor>`
    for kw in [" close to ", " next to ", " near ", " around "] {
        if let Some(pos) = lower.find(kw) {
            let before = trimmed[..pos].trim();
            let anchor = trimmed[pos + kw.len()..].trim();
            if !anchor.is_empty() {
                return Some(ParsedNearbyQuery {
                    what: clean_what_phrase(before),
                    radius_m: None,
                    direction: None,
                    anchor: anchor.to_string(),
                });
            }
        }
    }

    // 4. Pattern: `<category> in <anchor>` (e.g. `"parks in San Francisco"`, `"museums in Madrid"`)
    if let Some(pos) = lower.find(" in ") {
        let before = trimmed[..pos].trim();
        let anchor = trimmed[pos + 4..].trim();
        if !before.is_empty() && !anchor.is_empty() {
            let is_known_cat = tokenize(before).iter().any(|t| {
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
                return Some(ParsedNearbyQuery {
                    what: clean_what_phrase(before),
                    radius_m: Some(4_000.0),
                    direction: None,
                    anchor: anchor.to_string(),
                });
            }
        }
    }

    None
}

fn clean_what_phrase(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    for lead in ["find ", "show ", "search ", "nearest ", "closest ", "all "] {
        if s.to_ascii_lowercase().starts_with(lead) {
            s = s[lead.len()..].trim();
        }
    }
    if s.is_empty() || s.eq_ignore_ascii_case("places") || s.eq_ignore_ascii_case("anything") {
        None
    } else {
        Some(s.to_string())
    }
}

fn parse_unit_meters(unit: &str) -> Option<f64> {
    match unit.to_ascii_lowercase().as_str() {
        "m" | "meter" | "meters" | "metre" | "metres" => Some(1.0),
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => Some(1_000.0),
        "mi" | "mile" | "miles" => Some(1_609.344),
        "ft" | "feet" | "foot" => Some(0.3048),
        "yd" | "yard" | "yards" => Some(0.9144),
        _ => None,
    }
}

fn parse_distance_token(tok: &str) -> Option<f64> {
    let idx = tok
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tok.len());
    if idx == 0 || idx == tok.len() {
        return None;
    }
    let val: f64 = tok[..idx].parse().ok()?;
    let mult = parse_unit_meters(&tok[idx..])?;
    (val > 0.0 && val.is_finite()).then_some(val * mult)
}

fn parse_distance_and_anchor(after: &str) -> Option<(f64, Option<&'static str>, String)> {
    let s = after.trim();
    let lower = s.to_ascii_lowercase();
    let (dist_part, anchor) = [" of ", " from ", " around "]
        .iter()
        .find_map(|sep| {
            lower.find(sep).map(|p| (s[..p].trim(), s[p + sep.len()..].trim()))
        })?;
    if anchor.is_empty() {
        return None;
    }
    let parts: Vec<&str> = dist_part.split_whitespace().collect();
    let (dist_clean, dir) = if let Some(&last) = parts.last() {
        if let Some((dname, _)) = parse_cardinal_direction(last) {
            let cut = dist_part.len() - last.len();
            (dist_part[..cut].trim(), Some(dname))
        } else {
            (dist_part, None)
        }
    } else {
        (dist_part, None)
    };
    let rad_m = parse_distance_phrase(dist_clean)?;
    Some((rad_m, dir, anchor.to_string()))
}

fn parse_distance_phrase(phrase: &str) -> Option<f64> {
    let parts: Vec<&str> = phrase.split_whitespace().collect();
    if parts.len() == 1 {
        return parse_distance_token(parts[0]);
    }
    if parts.len() == 2 {
        let val: f64 = parts[0].parse().ok()?;
        let mult = parse_unit_meters(parts[1])?;
        return (val > 0.0 && val.is_finite()).then_some(val * mult);
    }
    None
}

fn split_trailing_distance(left: &str) -> Option<(&str, f64)> {
    let parts: Vec<&str> = left.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    // Check last single token like `"2km"` or `"500m"`.
    if let Some(rad) = parse_distance_token(parts[parts.len() - 1]) {
        let cut = left.len() - parts[parts.len() - 1].len();
        return Some((left[..cut].trim(), rad));
    }
    // Check last 2 tokens like `"2 km"` or `"1.5 miles"`.
    if parts.len() >= 2 {
        let tail = format!("{} {}", parts[parts.len() - 2], parts[parts.len() - 1]);
        if let Some(rad) = parse_distance_phrase(&tail) {
            let cut = left.rfind(parts[parts.len() - 2]).unwrap_or(0);
            return Some((left[..cut].trim(), rad));
        }
    }
    None
}

fn bearing_deg(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let phi1 = lat1.to_radians();
    let phi2 = lat2.to_radians();
    let dlam = (lon2 - lon1).to_radians();
    let y = dlam.sin() * phi2.cos();
    let x = phi1.cos() * phi2.sin() - phi1.sin() * phi2.cos() * dlam.cos();
    let deg = y.atan2(x).to_degrees();
    let norm = (deg + 360.0) % 360.0;
    (norm * 10.0).round() / 10.0
}

fn expand_filter_terms(filter: &str) -> Vec<String> {
    let norm = normalize_attribute(filter);
    let mut terms: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        if s.len() >= 2 && !terms.iter().any(|x| x == s) {
            terms.push(s.to_string());
        }
    };
    add(&norm);
    for tok in tokenize(filter) {
        add(&tok);
        // Simple English singularization for plurals (`"stations"` -> `"station"`, `"warehouses"` -> `"warehouse"`).
        if tok.len() > 4 && tok.ends_with("ies") {
            add(&format!("{}y", &tok[..tok.len() - 3]));
        } else if tok.len() > 3 && tok.ends_with('s') && !tok.ends_with("ss") {
            add(&tok[..tok.len() - 1]);
        }
        match tok.as_str() {
            "station" | "stations" | "transit" | "metro" | "subway" | "train" | "trains" | "tube" => {
                for syn in [
                    "station", "underground", "metro", "subway station", "rail", "train", "bart",
                    "caltrain", "gare", "bahnhof", "u-bahn", "s-bahn", "eki",
                ] {
                    add(syn);
                }
            }
            "hospital" | "hospitals" | "medical" | "clinic" | "clinics" => {
                for syn in [
                    "hospital",
                    "medical center",
                    "health center",
                    "medical",
                    "clinic",
                    "emergency room",
                    "emergency center",
                    "infirmary",
                    "urgent care",
                ] {
                    add(syn);
                }
            }
            "park" | "parks" | "garden" | "gardens" => {
                for syn in ["park", "garden", "gardens", "reserve", "arboretum"] {
                    add(syn);
                }
            }
            "museum" | "museums" => {
                for syn in ["museum", "museo", "musée", "musee", "pinacoteca", "gedenkstätte", "memorial"] {
                    add(syn);
                }
            }
            "gallery" | "galleries" => {
                for syn in ["gallery", "galerie", "galería", "museum", "museo"] {
                    add(syn);
                }
            }
            "library" | "libraries" => {
                for syn in ["library", "biblioteca", "bibliothèque", "bibliothek", "mediathek"] {
                    add(syn);
                }
            }
            "school" | "schools" | "university" | "universities" | "college" | "colleges" => {
                for syn in ["school", "academy", "college", "university", "campus", "institute"] {
                    add(syn);
                }
            }
            "hotel" | "hotels" | "lodging" => {
                for syn in ["hotel", "inn", "resort", "hostel", "suites", "motel"] {
                    add(syn);
                }
            }
            "airport" | "airports" => {
                for syn in ["airport", "aeroport", "aeropuerto", "flughafen", "international"] {
                    add(syn);
                }
            }
            "coffee" | "cafe" | "cafes" => {
                for syn in ["coffee", "cafe", "café", "espresso", "roasters", "starbucks", "peet"] {
                    add(syn);
                }
            }
            "warehouse" | "warehouses" | "depot" | "depots" | "hub" | "hubs" => {
                for syn in ["warehouse", "depot", "fulfillment", "distribution", "hub", "logistics"] {
                    add(syn);
                }
            }
            "charger" | "chargers" | "charging" | "ev" | "supercharger" => {
                for syn in ["charger", "charging", "supercharger", "ev"] {
                    add(syn);
                }
            }
            "store" | "stores" | "shop" | "shops" | "retail" | "branch" | "branches" => {
                for syn in ["store", "shop", "market", "flagship", "branch", "retail"] {
                    add(syn);
                }
            }
            _ => {}
        }
    }
    terms
}

fn category_exclude_terms(filter: &str) -> &'static [&'static str] {
    for tok in tokenize(filter) {
        match tok.as_str() {
            "park" | "parks" | "garden" | "gardens" => return crate::v4::POI_EXCL_PARK,
            "station" | "stations" | "transit" | "metro" | "subway" | "train" | "trains" | "tube" => {
                return &[
                    "fire station", "police station", "gas station", "petrol", "fuel",
                    "charging", "charger", "power station", "service station", "pumping station",
                    "food station", "radio station", "tv station", "car wash", "hotel",
                    "inn", "zedwell", "apartments", "supermarket", "sandwich", "airport",
                ];
            }
            "hospital" | "hospitals" | "medical" | "clinic" | "clinics" => {
                return crate::v4::POI_EXCL_HOSPITAL;
            }
            "museum" | "museums" => return crate::v4::POI_EXCL_MUSEUM,
            "warehouse" | "warehouses" | "depot" | "depots" | "hub" | "hubs" => {
                return &["hotel", "inn", "motel", "hostel", "suites", "resort", "apartments"];
            }
            _ => {}
        }
    }
    &[]
}

fn filter_category_mask(filter: &str) -> u16 {
    let mut mask = 0u16;
    for tok in tokenize(filter) {
        match tok.as_str() {
            "station" | "stations" | "transit" | "metro" | "subway" | "train" | "trains"
            | "tube" => mask |= POI_CAT_TRANSIT,
            "hospital" | "hospitals" | "medical" | "clinic" | "clinics" => {
                mask |= POI_CAT_HOSPITAL
            }
            "park" | "parks" | "garden" | "gardens" => mask |= POI_CAT_PARK,
            "museum" | "museums" | "gallery" | "galleries" => mask |= POI_CAT_MUSEUM,
            "library" | "libraries" => mask |= POI_CAT_LIBRARY,
            "school" | "schools" | "university" | "universities" | "college" | "colleges" => {
                mask |= POI_CAT_SCHOOL
            }
            "hotel" | "hotels" | "lodging" => mask |= POI_CAT_HOTEL,
            "airport" | "airports" => mask |= POI_CAT_AIRPORT,
            "coffee" | "cafe" | "cafes" => mask |= POI_CAT_COFFEE,
            "restaurant" | "restaurants" | "dining" => mask |= POI_CAT_RESTAURANT,
            "grocery" | "groceries" | "supermarket" | "supermarkets" => mask |= POI_CAT_GROCERY,
            "pharmacy" | "pharmacies" | "drugstore" => mask |= POI_CAT_PHARMACY,
            "bank" | "banks" => mask |= POI_CAT_BANK,
            "stadium" | "stadiums" | "arena" | "theater" | "theatre" => mask |= POI_CAT_STADIUM,
            "civic" | "embassy" | "police" => mask |= POI_CAT_CIVIC,
            _ => {}
        }
    }
    mask
}

fn has_excluded_term_words(haystack_lower: &str, words: &[&str], excludes: &[&str]) -> bool {
    excludes.iter().any(|&ex| {
        if ex.contains(' ') {
            haystack_lower.contains(ex)
        } else {
            words.contains(&ex)
        }
    })
}

fn has_excluded_term(haystack_lower: &str, excludes: &[&str]) -> bool {
    if excludes.is_empty() {
        return false;
    }
    let words: Vec<&str> = haystack_lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    has_excluded_term_words(haystack_lower, &words, excludes)
}

fn matches_filter_with_excludes(
    haystack_lower: &str,
    filter_terms: &[String],
    excludes: &[&str],
) -> bool {
    if filter_terms.is_empty() {
        return true;
    }
    let words: Vec<&str> = haystack_lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if has_excluded_term_words(haystack_lower, &words, excludes) {
        return false;
    }
    filter_terms.iter().any(|term| {
        if term.contains(' ') {
            haystack_lower.contains(term.as_str())
        } else {
            words.iter().any(|&w| {
                w == term.as_str()
                    || (term.len() >= 6 && w.starts_with(term.as_str()))
            })
        }
    })
}

fn find_shards_for_radius(
    shards: &[crate::format::ShardCatalogEntry],
    lat: f64,
    lon: f64,
    radius_m: f64,
) -> Vec<&crate::format::ShardCatalogEntry> {
    let deg_pad = (radius_m / 111_000.0) * 1.2;
    let lon_pad = deg_pad / lat.to_radians().cos().abs().max(0.2);
    let mut hits: Vec<&crate::format::ShardCatalogEntry> = shards
        .iter()
        .filter(|s| {
            lat + deg_pad >= s.min_lat
                && lat - deg_pad <= s.max_lat
                && lon + lon_pad >= s.min_lon
                && lon - lon_pad <= s.max_lon
        })
        .collect();
    if hits.is_empty() {
        if let Some(best) = pick_shard_for_point(shards, lat, lon) {
            hits.push(best);
        }
    }
    // Sort by smallest bbox area first (most specific metro/regional shard) and cap at 4 shards.
    hits.sort_by(|a, b| {
        let aa = (a.max_lat - a.min_lat) * (a.max_lon - a.min_lon);
        let ba = (b.max_lat - b.min_lat) * (b.max_lon - b.min_lon);
        aa.total_cmp(&ba)
    });
    hits.truncate(4);
    hits
}

struct ResolvedNearbyAnchor {
    lat: f64,
    lon: f64,
    label: Option<String>,
    radius_m: f64,
    filter: Option<String>,
    dir: Option<(&'static str, f64)>,
}

struct NearbyFilterCtx<'a> {
    anchor_lat: f64,
    anchor_lon: f64,
    radius_m: f64,
    dir: Option<(&'static str, f64)>,
    filter_terms: &'a [String],
    req_cat_mask: u16,
    exclude_terms: &'a [&'static str],
}

fn resolve_nearby_anchor(
    target: &TxgTarget,
    cache: &mut TxgCache,
    req: &TxgNearbyRequest,
) -> Result<Step<ResolvedNearbyAnchor>> {
    if let (Some(la), Some(lo)) = (req.lat, req.lon) {
        let filter = req
            .category
            .as_deref()
            .or(req.query.as_deref())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let dir = req.direction.as_deref().and_then(parse_cardinal_direction);
        return Ok(Step::Done(ResolvedNearbyAnchor {
            lat: la,
            lon: lo,
            label: None,
            radius_m: req.radius_m.clamp(50.0, 50_000.0),
            filter,
            dir,
        }));
    }
    let q = req
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("nearby requires either (lat, lon) or a relational query")
        })?;
    let (what, parsed_rad, parsed_dir, anchor_text) = match parse_nearby_query(q) {
        Some(p) => (p.what, p.radius_m, p.direction, p.anchor),
        None => (req.category.clone(), None, None, q.to_string()),
    };
    let anchor_opts = TxgQueryOptions {
        limit: 1,
        focus_lat: req.focus_lat,
        focus_lon: req.focus_lon,
    };
    let anchor_hit = match step_search(target, cache, &anchor_text, &anchor_opts)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(resp) => {
            cache.merge_query_stats(&resp.range_stats);
            resp.results.into_iter().next()
        }
    };
    let Some(hit) = anchor_hit else {
        bail!("could not resolve nearby anchor '{anchor_text}'");
    };
    Ok(Step::Done(ResolvedNearbyAnchor {
        lat: hit.lat,
        lon: hit.lon,
        label: Some(hit.label),
        radius_m: parsed_rad.unwrap_or(req.radius_m).clamp(50.0, 50_000.0),
        filter: req.category.clone().or(what),
        dir: req
            .direction
            .as_deref()
            .or(parsed_dir)
            .and_then(parse_cardinal_direction),
    }))
}

fn collect_overlay_nearby_hits(
    cache: &mut TxgCache,
    fctx: &NearbyFilterCtx<'_>,
    hits: &mut Vec<(u8, f64, TxgNearbyHit)>,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let ov_sites = collect_overlay_sites_in_radius(
        cache,
        fctx.anchor_lat,
        fctx.anchor_lon,
        fctx.radius_m,
        missing,
    )?;
    for (ov_name, site, d) in ov_sites {
        let brg = bearing_deg(fctx.anchor_lat, fctx.anchor_lon, site.lat, site.lon);
        if fctx
            .dir
            .is_some_and(|(_, target_brg)| angular_diff_deg(brg, target_brg) > 55.0)
        {
            continue;
        }
        let hay = format!(
            "{} {} {} {}",
            site.name.to_ascii_lowercase(),
            site.category.to_ascii_lowercase(),
            site.address.to_ascii_lowercase(),
            site.id.to_ascii_lowercase()
        );
        if !matches_filter_with_excludes(&hay, fctx.filter_terms, &[]) {
            continue;
        }
        let label = if !site.address.is_empty() {
            format!("{}, {}", site.name, site.address)
        } else {
            site.name.clone()
        };
        let cat = (!site.category.is_empty()).then(|| site.category.clone());
        let props = (!site.properties.as_object().is_some_and(|m| m.is_empty()))
            .then_some(site.properties);
        hits.push((
            0,
            d,
            TxgNearbyHit {
                label,
                name: site.name,
                lat: site.lat,
                lon: site.lon,
                layer: cat
                    .as_deref()
                    .map(|c| c.to_ascii_lowercase())
                    .unwrap_or_else(|| "overlay".to_string()),
                category: cat,
                distance_m: (d * 10.0).round() / 10.0,
                bearing_deg: brg,
                shard_id: format!("overlay:{ov_name}"),
                id: Some(site.id),
                properties: props,
            },
        ));
    }
    Ok(())
}

fn matches_planet_poi_category(e: &TxgEntity, hay: &str, fctx: &NearbyFilterCtx<'_>) -> bool {
    if (fctx.req_cat_mask & POI_CAT_PARK) != 0
        && e.layer == LAYER_VENUE
        && !(hay.contains("botanical")
            || hay.contains("arboretum")
            || hay.contains("national park")
            || hay.contains("state park"))
    {
        return false;
    }
    if (fctx.req_cat_mask & POI_CAT_MUSEUM) != 0
        && hay.contains("memorial")
        && !(hay.contains("museum")
            || hay.contains("museo")
            || hay.contains("musée")
            || hay.contains("musee")
            || hay.contains("pinacoteca")
            || hay.contains("gedenkstätte"))
        && e.popularity() < 0.55
    {
        return false;
    }
    if matches_filter_with_excludes(hay, fctx.filter_terms, fctx.exclude_terms) {
        return true;
    }
    if fctx.req_cat_mask == 0
        || (e.category_bits & fctx.req_cat_mask) == 0
        || has_excluded_term(hay, fctx.exclude_terms)
    {
        return false;
    }
    if (fctx.req_cat_mask & POI_CAT_TRANSIT) != 0 {
        !(hay.contains("subway") && !hay.contains("subway station"))
            && !hay.contains("bus station")
            && !hay.contains("ferry")
            && !hay.contains("tram")
            && !hay.contains("terminal")
            && !hay.contains("railway bridge")
            && !hay.contains("railway arch")
    } else if (fctx.req_cat_mask & POI_CAT_MUSEUM) != 0
        && !fctx
            .filter_terms
            .iter()
            .any(|t| t == "gallery" || t == "galerie")
    {
        !hay.contains("gallery") && !hay.contains("galerie")
    } else if (fctx.req_cat_mask & POI_CAT_PARK) != 0
        && !fctx.filter_terms.iter().any(|t| t == "playground")
    {
        !hay.contains("playground") || hay.contains("park")
    } else {
        true
    }
}

fn collect_planet_nearby_hits(
    target: &TxgTarget,
    cache: &mut TxgCache,
    fctx: &NearbyFilterCtx<'_>,
    hits: &mut Vec<(u8, f64, TxgNearbyHit)>,
    missing: &mut Vec<RangeReq>,
) -> Result<()> {
    let shard_specs: Vec<(String, Option<u32>)> = match target {
        TxgTarget::SingleShard { shard_path } => vec![(shard_path.clone(), None)],
        TxgTarget::Routed { router_path } => {
            if let Some(router) = cache.ensure_router(router_path, missing)? {
                find_shards_for_radius(&router.shards, fctx.anchor_lat, fctx.anchor_lon, fctx.radius_m)
                    .into_iter()
                    .filter(|s| cache.is_shard_available(&s.rel_path))
                    .map(|s| (s.rel_path.clone(), Some(s.shard_root_end)))
                    .collect()
            } else {
                Vec::new()
            }
        }
    };

    let mut loaded_roots: Vec<(String, std::sync::Arc<ShardRoot>)> = Vec::new();
    for (sp, hint) in shard_specs {
        if let Some(root) = cache.ensure_shard(&sp, hint, missing)? {
            loaded_roots.push((sp, root));
        }
    }
    if !missing.is_empty() {
        return Ok(());
    }

    let cached_router = cache.any_cached_router();
    let router_shards = cached_router.as_deref().map(|r| r.shards.as_slice());
    let p_cell = s2_cell_l30(fctx.anchor_lat, fctx.anchor_lon);
    let inner_cap = cover_point(
        fctx.anchor_lat,
        fctx.anchor_lon,
        (fctx.radius_m * 0.5).max(300.0),
        8,
    );
    let outer_cap = cover_point(fctx.anchor_lat, fctx.anchor_lon, fctx.radius_m, 16);
    for (sp, root) in &loaded_roots {
        let macros = cache
            .get_shard_admin_names(sp, root.compression, root.admin_names_block, missing)?
            .unwrap_or_default();
        let mut ents: Vec<TxgEntity> = Vec::new();
        if !root.poi_fences.is_empty() {
            let mut poi_fences: Vec<PoiFence> = Vec::new();
            for pf in root.find_poi_blocks_for_s2_range(p_cell, p_cell, 1) {
                push_unique_fence(&mut poi_fences, pf, 96, |f| f.block.offset);
            }
            for cap in [&inner_cap, &outer_cap] {
                collect_s2_fences_for_cells(
                    &mut poi_fences,
                    cap.cells(),
                    24,
                    96,
                    |lo, hi, lim| root.find_poi_blocks_for_s2_range(lo, hi, lim),
                    |f| f.block.offset,
                );
            }
            for pf in poi_fences {
                if let Some(rows) =
                    cache.get_shard_poi_block(sp, root.compression, pf, missing)?
                {
                    ents.extend(rows.iter().cloned());
                }
            }
        } else {
            let mut ent_fences: Vec<EntFence> = Vec::new();
            for ef in root.find_ent_blocks_for_s2_range(p_cell, p_cell, 1) {
                push_unique_fence(&mut ent_fences, ef, 32, |f| f.block.offset);
            }
            for cap in [&inner_cap, &outer_cap] {
                collect_s2_fences_for_cells(
                    &mut ent_fences,
                    cap.cells(),
                    6,
                    32,
                    |lo, hi, lim| root.find_ent_blocks_for_s2_range(lo, hi, lim),
                    |f| f.block.offset,
                );
            }
            for ef in ent_fences {
                if let Some(rows) =
                    cache.get_shard_ent_block(sp, root.compression, ef, missing)?
                {
                    ents.extend(rows.iter().cloned());
                }
            }
        }
        if !missing.is_empty() {
            continue;
        }

        // Detect city-centroid Overture POI dumps (>= 3 distinct Overture POIs stacked at the same 1e-5 deg coord).
        let mut ov_coord_counts: HashMap<(i32, i32), usize> = HashMap::new();
        for e in &ents {
            if e.source == SOURCE_OVERTURE && is_poi_layer(e.layer) {
                let key = ((e.lat * 1e5).round() as i32, (e.lon * 1e5).round() as i32);
                *ov_coord_counts.entry(key).or_insert(0) += 1;
            }
        }

        let mut seen_hids: HashSet<u32> = HashSet::new();
        for e in ents {
            if !seen_hids.insert(e.hilbert_id) || !is_poi_layer(e.layer) {
                continue;
            }
            if e.source == SOURCE_OVERTURE {
                let key = ((e.lat * 1e5).round() as i32, (e.lon * 1e5).round() as i32);
                if ov_coord_counts.get(&key).copied().unwrap_or(0) >= 3 {
                    continue;
                }
            }
            let d = haversine_meters(fctx.anchor_lat, fctx.anchor_lon, e.lat, e.lon);
            if d > fctx.radius_m {
                continue;
            }
            let brg = bearing_deg(fctx.anchor_lat, fctx.anchor_lon, e.lat, e.lon);
            if fctx
                .dir
                .is_some_and(|(_, target_brg)| angular_diff_deg(brg, target_brg) > 55.0)
            {
                continue;
            }
            let hay = format!("{} {}", e.name.to_ascii_lowercase(), layer_name(e.layer));
            if !matches_planet_poi_category(&e, &hay, fctx) {
                continue;
            }
            let mut comps = resolve_txg_admin_for_entity(
                &macros,
                &[],
                e.lat,
                e.lon,
                e.parent_admins,
                NO_ADMIN,
            );
            backfill_unambiguous_shard_country(
                &mut comps,
                &root.shard_id,
                &macros,
                router_shards,
                e.lat,
                e.lon,
            );
            let label = format_address_label(&e.name, &comps);
            let tier = if e.layer == LAYER_VENUE {
                4
            } else if e.source != SOURCE_OVERTURE && e.popularity() >= 0.55 {
                1
            } else if e.source == SOURCE_OVERTURE {
                2
            } else {
                3
            };
            let prox = 1.0 / (1.0 + d / (fctx.radius_m * 0.45).max(200.0));
            let src_w = match tier {
                1 => 0.95,
                2 => 0.55,
                3 => 0.20,
                _ => 0.0,
            };
            let layer_w = if matches!(e.layer, LAYER_CAMPUS | LAYER_LANDMARK) {
                0.45
            } else {
                0.15
            };
            let primary_cat_w = if fctx.req_cat_mask == 0 {
                0.0
            } else if ((fctx.req_cat_mask & POI_CAT_MUSEUM) != 0
                && (hay.contains("museum")
                    || hay.contains("museo")
                    || hay.contains("musée")
                    || hay.contains("musee")
                    || hay.contains("pinacoteca")))
                || ((fctx.req_cat_mask & POI_CAT_PARK) != 0
                    && (hay.contains("park")
                        || hay.contains("garden")
                        || hay.contains("parque")
                        || hay.contains("parc")))
                || ((fctx.req_cat_mask & POI_CAT_LIBRARY) != 0
                    && (hay.contains("library")
                        || hay.contains("biblioteca")
                        || hay.contains("bibliothèque")
                        || hay.contains("bibliothek")))
                || ((fctx.req_cat_mask & POI_CAT_TRANSIT) != 0
                    && (hay.contains("station")
                        || hay.contains("underground")
                        || hay.contains("tube")
                        || hay.contains("metro")))
                || ((fctx.req_cat_mask & POI_CAT_HOSPITAL) != 0
                    && (hay.contains("hospital")
                        || hay.contains("medical center")
                        || hay.contains("infirmary")
                        || hay.contains("clinic")))
            {
                0.35
            } else {
                0.0
            };
            let rank_score = prox * 2.5 + e.popularity() * 1.8 + src_w + layer_w + primary_cat_w;
            hits.push((
                tier,
                rank_score,
                TxgNearbyHit {
                    label,
                    name: e.name,
                    lat: e.lat,
                    lon: e.lon,
                    layer: layer_name(e.layer).to_string(),
                    category: None,
                    distance_m: (d * 10.0).round() / 10.0,
                    bearing_deg: brg,
                    shard_id: root.shard_id.clone(),
                    id: None,
                    properties: None,
                },
            ));
        }
    }
    Ok(())
}

fn dedup_nearby_hits(
    mut hits: Vec<(u8, f64, TxgNearbyHit)>,
    limit: usize,
    req_cat_mask: u16,
) -> Vec<TxgNearbyHit> {
    // Private TXGO overlays (`tier == 0`) sort strictly by distance; planet POIs sort by rank score.
    hits.sort_by(|a, b| {
        let a_ov = a.0 == 0;
        let b_ov = b.0 == 0;
        b_ov.cmp(&a_ov).then_with(|| {
            if a_ov {
                a.2.distance_m.total_cmp(&b.2.distance_m)
            } else {
                b.1.total_cmp(&a.1)
                    .then_with(|| a.2.distance_m.total_cmp(&b.2.distance_m))
            }
        })
    });

    let nearby_core_tokens = |name: &str| -> Vec<String> {
        normalize_attribute(name)
            .split_whitespace()
            .filter(|&w| {
                w.len() >= 3
                    && !matches!(
                        w,
                        "the" | "and" | "del" | "los" | "las" | "de" | "la" | "el" | "of"
                            | "museum" | "museo" | "nacional" | "national" | "extension"
                            | "station" | "tube" | "underground" | "railway" | "train"
                            | "london" | "park" | "garden" | "gardens" | "library" | "biblioteca"
                            | "publica" | "municipal" | "hospital" | "center" | "centre"
                    )
            })
            .map(str::to_string)
            .collect()
    };

    let mut results: Vec<TxgNearbyHit> = Vec::with_capacity(limit);
    let mut result_cores: Vec<Vec<String>> = Vec::with_capacity(limit);
    let mut cell_counts: HashMap<(i32, i32), usize> = HashMap::new();
    for (tier, _, hit) in hits {
        let cand_core = if tier > 0 {
            nearby_core_tokens(&hit.name)
        } else {
            Vec::new()
        };
        let dup = results.iter().enumerate().any(|(idx, e)| {
            let sep_m = haversine_meters(e.lat, e.lon, hit.lat, hit.lon);
            if e.name.eq_ignore_ascii_case(&hit.name) && sep_m < 140.0 {
                return true;
            }
            // Collapse co-located multilingual/source duplicates of the exact same venue
            // (e.g. `City Botanic Gardens` + `Jardín Botánico`, or `St Pancras` + `Gare St.pancras`).
            if tier > 0 && req_cat_mask != 0 && sep_m < 55.0 {
                return true;
            }
            if tier > 0 && sep_m < 160.0 && !cand_core.is_empty() && !result_cores[idx].is_empty() {
                let ec = &result_cores[idx];
                let shared = cand_core.iter().filter(|t| ec.contains(t)).count();
                let min_len = cand_core.len().min(ec.len());
                if shared == min_len && min_len >= 1 {
                    return true;
                }
            }
            false
        });
        if dup {
            continue;
        }
        if tier > 0 {
            let ckey = ((hit.lat * 1e4).round() as i32, (hit.lon * 1e4).round() as i32);
            let cnt = cell_counts.entry(ckey).or_insert(0);
            if *cnt >= 2 {
                continue;
            }
            *cnt += 1;
        }
        results.push(hit);
        result_cores.push(cand_core);
        if results.len() >= limit {
            break;
        }
    }
    results
}

/// Sans-I/O serverless nearby & relational spatial search across planet shards and mounted overlays.
pub fn step_nearby(
    target: &TxgTarget,
    cache: &mut TxgCache,
    req: &TxgNearbyRequest,
) -> Result<Step<TxgNearbyResponse>> {
    let limit = if req.limit == 0 { 10 } else { req.limit.min(100) };
    let anchor = match resolve_nearby_anchor(target, cache, req)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(a) => a,
    };
    let filter_terms = anchor
        .filter
        .as_deref()
        .map(expand_filter_terms)
        .unwrap_or_default();
    let req_cat_mask = anchor
        .filter
        .as_deref()
        .map(filter_category_mask)
        .unwrap_or(0);
    let exclude_terms = anchor
        .filter
        .as_deref()
        .map(category_exclude_terms)
        .unwrap_or(&[]);
    let fctx = NearbyFilterCtx {
        anchor_lat: anchor.lat,
        anchor_lon: anchor.lon,
        radius_m: anchor.radius_m,
        dir: anchor.dir,
        filter_terms: &filter_terms,
        req_cat_mask,
        exclude_terms,
    };

    let mut missing: Vec<RangeReq> = Vec::new();
    let mut hits: Vec<(u8, f64, TxgNearbyHit)> = Vec::new();
    if req.include_overlays && cache.has_overlays() {
        collect_overlay_nearby_hits(cache, &fctx, &mut hits, &mut missing)?;
    }
    if req.include_planet {
        collect_planet_nearby_hits(target, cache, &fctx, &mut hits, &mut missing)?;
    }
    if !missing.is_empty() {
        return Ok(Step::NeedRanges(missing));
    }

    let results = dedup_nearby_hits(hits, limit, req_cat_mask);
    Ok(Step::Done(TxgNearbyResponse {
        anchor_lat: anchor.lat,
        anchor_lon: anchor.lon,
        anchor_label: anchor.label,
        radius_m: anchor.radius_m,
        filter: anchor.filter,
        direction: anchor.dir.map(|(d, _)| d.to_string()),
        count: results.len(),
        results,
        range_stats: cache.take_query_stats(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relational_nearby_parser_extracts_what_radius_and_anchor() {
        let p1 = parse_nearby_query("stations within 2km of 10 Downing Street, London").unwrap();
        assert_eq!(p1.what.as_deref(), Some("stations"));
        assert_eq!(p1.radius_m, Some(2000.0));
        assert_eq!(p1.anchor, "10 Downing Street, London");

        let p2 = parse_nearby_query("warehouses within 5 miles of 4865 Mission St, San Francisco").unwrap();
        assert_eq!(p2.what.as_deref(), Some("warehouses"));
        assert!((p2.radius_m.unwrap() - 8046.72).abs() < 0.1);
        assert_eq!(p2.anchor, "4865 Mission St, San Francisco");

        let p3 = parse_nearby_query("coffee near Golden Gate Bridge").unwrap();
        assert_eq!(p3.what.as_deref(), Some("coffee"));
        assert_eq!(p3.radius_m, None);
        assert_eq!(p3.anchor, "Golden Gate Bridge");

        let p4 = parse_nearby_query("hospitals 800m from SFO").unwrap();
        assert_eq!(p4.what.as_deref(), Some("hospitals"));
        assert_eq!(p4.radius_m, Some(800.0));
        assert_eq!(p4.direction, None);
        assert_eq!(p4.anchor, "SFO");

        let p5 = parse_nearby_query("stations within 2km north of 10 Downing Street, London").unwrap();
        assert_eq!(p5.what.as_deref(), Some("stations"));
        assert_eq!(p5.radius_m, Some(2000.0));
        assert_eq!(p5.direction, Some("north"));
        assert_eq!(p5.anchor, "10 Downing Street, London");

        let p6 = parse_nearby_query("museums east of Puerta del Sol, Madrid").unwrap();
        assert_eq!(p6.what.as_deref(), Some("museums"));
        assert_eq!(p6.radius_m, None);
        assert_eq!(p6.direction, Some("east"));
        assert_eq!(p6.anchor, "Puerta del Sol, Madrid");

        let p7 = parse_nearby_query("parks in San Francisco").unwrap();
        assert_eq!(p7.what.as_deref(), Some("parks"));
        assert_eq!(p7.radius_m, Some(4000.0));
        assert_eq!(p7.direction, None);
        assert_eq!(p7.anchor, "San Francisco");
    }
}
