//! Public request/response types, layer constants, and target descriptors for the Sans-I/O TXG engine.

use serde::{Deserialize, Serialize};


/// Layer constants matching `texspace_ingest::Layer` discriminants.
pub const LAYER_COUNTRY: u8 = 0;
pub const LAYER_REGION: u8 = 1;
pub const LAYER_COUNTY: u8 = 2;
pub const LAYER_LOCALITY: u8 = 3;
pub const LAYER_MACROHOOD: u8 = 4;
pub const LAYER_NEIGHBOURHOOD: u8 = 5;
pub const LAYER_MICROHOOD: u8 = 6;
pub const LAYER_POSTALCODE: u8 = 7;
pub const LAYER_CAMPUS: u8 = 8;
pub const LAYER_STREET: u8 = 9;
pub const LAYER_LANDMARK: u8 = 10;
pub const LAYER_VENUE: u8 = 11;
pub const LAYER_ADDRESS: u8 = 12;
pub const LAYER_PARCEL: u8 = 13;

#[inline]
pub(super) fn is_macro_admin_layer(layer: u8) -> bool {
    matches!(layer, LAYER_COUNTRY..=LAYER_LOCALITY)
}

#[inline]
pub(super) fn is_admin_or_subadmin_layer(layer: u8) -> bool {
    matches!(layer, LAYER_COUNTRY..=LAYER_NEIGHBOURHOOD)
}

#[inline]
pub(super) fn is_admin_division_layer(layer: u8) -> bool {
    matches!(layer, LAYER_COUNTRY..=LAYER_MICROHOOD | LAYER_POSTALCODE)
}

#[inline]
pub(super) fn is_container_layer(layer: u8) -> bool {
    matches!(layer, LAYER_COUNTRY..=LAYER_MACROHOOD | LAYER_POSTALCODE)
}

#[inline]
pub(super) fn is_poi_layer(layer: u8) -> bool {
    matches!(layer, LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE)
}

pub fn layer_name(layer: u8) -> &'static str {
    match layer {
        0 => "country",
        1 => "region",
        2 => "county",
        3 => "locality",
        4 => "macrohood",
        5 => "neighbourhood",
        6 => "microhood",
        7 => "postalcode",
        8 => "campus",
        9 => "street",
        10 => "landmark",
        11 => "venue",
        12 => "address",
        13 => "parcel",
        _ => "venue",
    }
}

/// Initial speculative read size for a file's header + root block when `root_end` isn't known yet
/// (384 KiB comfortably covers the full 128-shard 450M-rooftop planet `router.txg` root in 1 single RTT).
pub const INITIAL_PROBE_BYTES: u32 = 393_216;

/// One HTTP `Range: bytes=offset..(offset + len - 1)` request emitted by the Sans-I/O engine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RangeReq {
    /// Archive path relative to base URL/directory (e.g. `"router.txg"` or `"shards/us_ca.txg"`).
    pub path: String,
    pub offset: u64,
    pub len: u32,
    /// When `true` (initial speculative `0..131072` probe), callers may return fewer bytes if EOF is reached.
    pub clamp_eof: bool,
}

/// Exact network/IO telemetry recorded for every query.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RangeStats {
    pub rtt_rounds: u32,
    pub range_requests: u32,
    pub cache_hits: u32,
    pub bytes_fetched: u64,
}

/// Outcome of one Sans-I/O engine step.
#[derive(Clone, Debug)]
pub enum Step<T> {
    NeedRanges(Vec<RangeReq>),
    Done(T),
}

/// Query options shared by search, verify, and autocomplete.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgQueryOptions {
    pub limit: usize,
    pub focus_lat: Option<f64>,
    pub focus_lon: Option<f64>,
}

/// A single geocoding hit returned by TXG search / autocomplete.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgHit {
    pub label: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    pub match_level: String,
    pub confidence: f64,
    pub score: f64,
    pub shard_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlights: Vec<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicting_tokens: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<TxgComponents>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbox: Option<[f64; 4]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polygon: Option<Vec<[f64; 2]>>,
    /// Optional GeoJSON `Polygon` or `MultiPolygon` boundary for regions, cities, postcodes, or cells.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geometry: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f64>,
    /// Optional custom JSON properties attached to private overlay hits (`TXGO` / `mountGeoJSON`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<serde_json::Value>,
    /// Optional 20-dimensional ranking/calibration feature vector (emitted only with `--dump-features`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_features: Option<Vec<f32>>,
}

impl TxgHit {
    /// Construct a hit from a parsed direct coordinate/cell/Plus-Code location (`0` Range requests).
    pub(super) fn from_direct_location(
        loc: texspace_spatial::DirectLocation,
        trimmed: &str,
    ) -> Self {
        let geometry = loc
            .polygon
            .as_ref()
            .map(|ring| serde_json::json!({ "type": "Polygon", "coordinates": [ring] }));
        Self {
            label: loc.label,
            name: trimmed.to_string(),
            lat: loc.lat,
            lon: loc.lon,
            layer: loc.kind.to_string(),
            match_level: loc.kind.to_string(),
            confidence: 0.99,
            score: 12.0,
            shard_id: "direct".to_string(),
            matched_tokens: vec![trimmed.to_string()],
            bbox: loc.bbox,
            polygon: loc.polygon,
            geometry,
            zoom: loc.zoom,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgComponents {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub street: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbourhood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub county: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// ISO 3166-1 alpha-2 country code (e.g. `"US"`, `"DE"`, `"JP"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country_code: Option<String>,
}

impl TxgComponents {
    /// Populate `country_code` (ISO 3166-1 alpha-2) from `country` (or unambiguous autonomous
    /// territory `region`/`locality` such as Hong Kong, Macao, Puerto Rico when `country` is absent).
    pub fn sync_country_code(&mut self) {
        let code = self
            .country
            .as_deref()
            .and_then(crate::country_code::country_name_to_iso2)
            .or_else(|| {
                if self.country.is_none() {
                    crate::country_code::territory_fallback_iso2(
                        self.region.as_deref(),
                        self.locality.as_deref(),
                    )
                } else {
                    None
                }
            });
        self.country_code = code.map(str::to_string);
    }

    /// Set the component for an admin/street/postcode primary entity and clear any finer sub-admin fields.
    pub(super) fn clamp_to_layer(&mut self, layer: u8, name: String) {
        match layer {
            LAYER_STREET => self.street = Some(name),
            LAYER_COUNTRY => {
                self.country = Some(name);
                self.region = None;
                self.county = None;
                self.locality = None;
                self.postcode = None;
                self.neighbourhood = None;
            }
            LAYER_REGION => {
                self.region = Some(name);
                self.county = None;
                self.locality = None;
                self.postcode = None;
                self.neighbourhood = None;
            }
            LAYER_COUNTY => {
                self.county = Some(name);
                self.locality = None;
                self.postcode = None;
                self.neighbourhood = None;
            }
            LAYER_LOCALITY => {
                self.locality = Some(name);
                self.postcode = None;
                self.neighbourhood = None;
            }
            LAYER_POSTALCODE => self.postcode = Some(name),
            _ => {}
        }
        self.sync_country_code();
    }

    pub(super) fn compatible_country(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (&self.country_code, &other.country_code) {
            return a == b;
        }
        self.country.as_ref().zip(other.country.as_ref()).is_none_or(|(a, b)| a == b)
    }

    /// Backfill any `None` administrative fields from `other`, returning `true` if any slot changed.
    pub(super) fn merge_missing_from(&mut self, other: &TxgComponents) -> bool {
        if !self.compatible_country(other) {
            return false;
        }
        let mut changed = false;
        for (dst, src) in [
            (&mut self.country, &other.country),
            (&mut self.region, &other.region),
            (&mut self.county, &other.county),
            (&mut self.locality, &other.locality),
            (&mut self.neighbourhood, &other.neighbourhood),
            (&mut self.postcode, &other.postcode),
        ] {
            if dst.is_none() && src.is_some() {
                *dst = src.clone();
                changed = true;
            }
        }
        if changed || (self.country_code.is_none() && other.country_code.is_some()) {
            self.sync_country_code();
            if self.country_code.is_none() && other.country_code.is_some() {
                self.country_code = other.country_code.clone();
            }
        }
        changed
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgSearchResponse {
    pub query: String,
    pub count: usize,
    pub results: Vec<TxgHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgReverseHit {
    pub label: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    pub layer: String,
    pub match_level: String,
    pub distance_m: f64,
    pub confidence: f64,
    pub shard_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    pub components: TxgComponents,
    /// Optional custom JSON properties attached to private overlay hits (`TXGO` / `mountGeoJSON`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgReverseResponse {
    pub lat: f64,
    pub lon: f64,
    pub count: usize,
    pub results: Vec<TxgReverseHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgVerifyResponse {
    pub query: String,
    pub verified: bool,
    pub deliverable: bool,
    pub status: String,
    pub precision: String,
    pub confidence: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    pub components: TxgComponents,
    pub formatted_lines: Vec<String>,
    pub corrections: Vec<String>,
    pub conflicting_tokens: Vec<String>,
    pub alternatives: Vec<TxgHit>,
    pub range_stats: RangeStats,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgPrefetchResponse {
    pub router_loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shard_path: Option<String>,
    pub macro_admins_loaded: usize,
    pub range_stats: RangeStats,
}


// ---------------------------------------------------------------------------
// Engine Target Configuration
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum TxgTarget {
    /// Global multi-shard archive anchored at `router.txg` (e.g. `"router.txg"`).
    Routed { router_path: String },
    /// Standalone single shard (e.g. `"us_ca.txg"`).
    SingleShard { shard_path: String },
}

