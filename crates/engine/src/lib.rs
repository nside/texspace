pub mod autocomplete;
pub use texspace_text::{gbdt_model, ranker};
pub mod relational;
pub(crate) mod rescue;
pub mod resolve;
pub mod reverse;
pub mod router;
pub mod search;
pub mod structured;
pub mod subsequence;
pub mod verification;

use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use texspace_index::IndexReader;
use texspace_ingest::parcels::normalize_apn;
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, cover_rect, parse_direct_location, Footprint, S2Footprint};
use texspace_text::{extract_sub_premise, tokenize};

pub use texspace_index::{
    GeoIpAsnInput, GeoIpBlockInput, GeoIpBuilder, GeoIpMetadata, GeoIpReader, GeoIpResult,
    OsmDeltaMetadata, OsmDeltaStore, TimezoneBuilder, TimezoneMetadata, TimezonePolygonInput,
    TimezoneReader, TimezoneResult,
};
pub use autocomplete::execute_autocomplete;
pub use relational::{
    execute_nearby, parse_relational_query, to_compact_nearby_json, to_pelias_nearby_geojson,
    CardinalDirection, NearbyAnchor, NearbyQuery, NearbyResponse, NearbyResult,
};
pub use resolve::SearchResult;
pub use reverse::{
    execute_reverse, to_compact_reverse_json, to_pelias_reverse_geojson, ReverseHierarchy,
    ReverseOptions, ReverseResponse, ReverseResult,
};
pub use router::{EngineMetadata, OverlayDescriptor, TexspaceEngine};
pub use search::{Amr, SearchConfig};
pub use structured::{
    execute_structured, to_compact_structured_json, to_pelias_structured_geojson, StructuredQuery,
    StructuredResponse,
};
pub use verification::{
    build_verification, compute_autocomplete_highlights, extract_components, format_postal_lines,
    to_verify_json, AddressComponents, VerificationSummary,
};

/// Domain-specific ranking profile controlling tie-breaking and fallback trade-offs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RankingProfile {
    /// General-purpose GBDT + calibrated confidence (default).
    #[default]
    Balanced,
    /// Last-mile logistics: strongly rewards rooftop/parcel/building pins; penalizes broad fallbacks.
    Delivery,
    /// Property & underwriting: prioritizes parcel polygons, APNs/TMKs, and situs matches.
    RealEstate,
    /// Consumer maps & travel: elevates popular landmarks, campuses, venues, and localities.
    Consumer,
    /// Dispatch / E911: prioritizes exact intersections, addresses, directional concordance; suppresses weak fallbacks.
    Emergency,
}

impl RankingProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::Delivery => "delivery",
            Self::RealEstate => "real_estate",
            Self::Consumer => "consumer",
            Self::Emergency => "emergency",
        }
    }
}

impl FromStr for RankingProfile {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "balanced" | "default" => Ok(Self::Balanced),
            "delivery" | "logistics" | "routing" => Ok(Self::Delivery),
            "real_estate" | "real-estate" | "realestate" | "parcel" => Ok(Self::RealEstate),
            "consumer" | "travel" | "poi" => Ok(Self::Consumer),
            "emergency" | "dispatch" | "e911" => Ok(Self::Emergency),
            other => bail!(
                "unknown ranking profile '{other}' (expected: balanced, delivery, real_estate, consumer, emergency)"
            ),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct QueryOptions {
    pub limit: usize,
    pub focus_point: Option<(f64, f64)>,
    /// Optional bounding box `(min_lat, min_lon, max_lat, max_lon)` used as `initial_focus`.
    pub boundary_rect: Option<(f64, f64, f64, f64)>,
    pub explain: bool,
    /// Domain-specific ranking profile (`balanced`, `delivery`, `real_estate`, `consumer`, `emergency`).
    pub profile: RankingProfile,
    /// When true, attach the 20-element GBDT feature vector to each candidate (used for offline LTR training).
    pub include_features: bool,
    pub search_config: SearchConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueryTimingsMs {
    pub subsequence_ms: f64,
    pub texspace_dfs_ms: f64,
    pub resolve_rank_ms: f64,
    pub total_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExplainAmr {
    pub subseq: String,
    pub matched_attr: String,
    pub text_score: f64,
    pub idf: f64,
    pub entity_count: u32,
    pub footprint_cells: usize,
    pub exact: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExplainTrace {
    pub tokens: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_shards: Vec<String>,
    pub amrs: Vec<ExplainAmr>,
    pub states_explored: usize,
    pub raw_interpretations: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub results: Vec<SearchResult>,
    pub timings: QueryTimingsMs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<ExplainTrace>,
}

/// Top-level TEXSPACE query execution pipeline:
///   1. Tokenize + Subsequence Mapping (exact + trigram fuzzy lookup in SQLite)
///   2. In-RAM TEXSPACE S2 search (zero SQLite calls in DFS loop)
///   3. Entity resolution + geometric intersection + house-number refiner + composite ranking
pub fn execute_query(
    reader: &IndexReader,
    query: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t_total = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    // 0. Fast-path direct coordinates, S2/H3 cells, Slippy tiles, quadkeys, geohashes, Plus Codes,
    //    DMS/DDM, WKT, `geo:` URIs, and map URLs, enriched with reverse context.
    if let Some(loc) = parse_direct_location(query) {
        let rev = execute_reverse(
            reader,
            loc.lat,
            loc.lon,
            &ReverseOptions {
                limit: 1,
                max_radius_m: 500.0,
            },
        )
        .ok();
        let top_rev = rev.and_then(|r| r.results.into_iter().next());
        let is_named_cell = matches!(
            loc.kind,
            "s2" | "h3" | "tile" | "quadkey" | "geohash" | "plus_code" | "wkt"
        );
        let (label, apn, parcel_geometry) = match top_rev {
            Some(r) if is_named_cell => (
                format!("{} — {}", loc.label, r.label),
                r.apn,
                r.parcel_geometry,
            ),
            Some(r) => (
                format!("{} ({:.5}, {:.5})", r.label, loc.lat, loc.lon),
                r.apn,
                r.parcel_geometry,
            ),
            None => (loc.label.clone(), None, None),
        };
        let direct_geom = loc
            .polygon
            .as_ref()
            .map(|ring| serde_json::json!({ "type": "Polygon", "coordinates": [ring] }));
        let ms = t_total.elapsed().as_secs_f64() * 1000.0;
        return Ok(SearchResponse {
            query: query.to_string(),
            results: vec![SearchResult {
                entity_id: 0,
                source: Source::Osm,
                layer: Layer::Address,
                source_id: format!("{}:{:.6}:{:.6}", loc.kind, loc.lat, loc.lon),
                name: query.trim().to_string(),
                label,
                lat: loc.lat,
                lon: loc.lon,
                score: 10.5,
                confidence: 0.99,
                match_type: loc.kind.to_string(),
                match_level: loc.kind.to_string(),
                housenumber: None,
                unit: None,
                apn,
                parcel_geometry,
                matched_attributes: vec![query.trim().to_string()],
                matched_tokens: vec![query.trim().to_string()],
                unmatched_tokens: Vec::new(),
                conflicting_tokens: Vec::new(),
                rank_features: None,
                bbox: loc.bbox,
                polygon: loc.polygon,
                geometry: direct_geom,
                zoom: loc.zoom,
            }],
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: ms,
                total_ms: ms,
            },
            explain: None,
        });
    }

    // Bound adversarial/malformed query inputs (e.g. 10 KB accidental paste or 200-token essay)
    // at a valid UTF-8 char boundary and <= 32 tokens so subsequence enumeration & u64 bitmasks
    // remain O(1) memory and bounded latency.
    let bounded_query = if query.len() > 512 {
        let mut end = 512;
        while end > 0 && !query.is_char_boundary(end) {
            end -= 1;
        }
        &query[..end]
    } else {
        query
    };
    let mut tokens = tokenize(bounded_query);
    if tokens.len() > 32 {
        tokens.truncate(32);
    }
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: query.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    // 0b. Sub-premise & secondary unit extraction (`Apt 4B`, `Suite 300`, `#2B`, `Floor 3`, `PO Box 1234`),
    //     plus mid-query parenthetical bridge mask (`Hammersmith (H&C Line) Underground Station`).
    let sub_premise = extract_sub_premise(bounded_query, &tokens);
    let unit_skip_mask = sub_premise.as_ref().map(|u| u.token_mask).unwrap_or(0);
    let paren_mask = subsequence::compute_mid_paren_mask(bounded_query, &tokens);

    // 1. Subsequence Mapping -> candidate AMRs (skipping sub-premise tokens so units never pollute AMRs)
    let t1 = Instant::now();
    let amrs = subsequence::map_subsequences_with_masks(
        reader,
        &tokens,
        &opts.search_config,
        unit_skip_mask,
        paren_mask,
    )?;
    let subsequence_ms = t1.elapsed().as_secs_f64() * 1000.0;

    // 2. In-RAM TEXSPACE DFS
    let t2 = Instant::now();
    let initial_focus = match opts.boundary_rect {
        Some((min_la, min_lo, max_la, max_lo)) => cover_rect(min_la, min_lo, max_la, max_lo, 32),
        None => S2Footprint::world(),
    };
    let search_out = search::run_texspace(&amrs, &initial_focus, &opts.search_config);
    let texspace_dfs_ms = t2.elapsed().as_secs_f64() * 1000.0;

    // 3. Entity resolution + geometric refinement + parcel/address/interpolation refiner + ranking
    let t3 = Instant::now();
    let mut results = resolve::resolve_and_rank_with_unit(
        reader,
        &tokens,
        &amrs,
        &search_out.interpretations,
        opts.focus_point,
        opts.profile,
        opts.include_features,
        limit,
        sub_premise.as_ref(),
    )?;

    // 3b. Direct exact APN / Hawaii TMK lookup (e.g. "7261-001", "TMK 1-2-1-010:042 Honolulu").
    let apn_hits = resolve_direct_apn_queries(reader, query, &tokens, &search_out.interpretations, opts.profile)?;
    if !apn_hits.is_empty() {
        results.extend(apn_hits);
        results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
        results.truncate(limit);
    }

    let resolve_rank_ms = t3.elapsed().as_secs_f64() * 1000.0;

    let explain = if opts.explain {
        Some(ExplainTrace {
            tokens,
            routed_shards: Vec::new(),
            amrs: amrs
                .iter()
                .map(|a| ExplainAmr {
                    subseq: a.subseq.text.clone(),
                    matched_attr: a.attr.norm.clone(),
                    text_score: a.text_score,
                    idf: a.attr.idf,
                    entity_count: a.attr.entity_count,
                    footprint_cells: a.attr.footprint.cells().len(),
                    exact: a.exact,
                })
                .collect(),
            states_explored: search_out.states_explored,
            raw_interpretations: search_out.interpretations.len(),
        })
    } else {
        None
    };

    Ok(SearchResponse {
        query: query.to_string(),
        results,
        timings: QueryTimingsMs {
            subsequence_ms,
            texspace_dfs_ms,
            resolve_rank_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        explain,
    })
}

/// Convert a `SearchResponse` into a Pelias-compatible GeoJSON FeatureCollection.
pub fn to_pelias_geojson(resp: &SearchResponse) -> serde_json::Value {
    to_pelias_geojson_inner(resp, false)
}

/// Convert an autocomplete `SearchResponse` into Pelias GeoJSON with checkout highlight spans & components.
pub fn to_pelias_autocomplete_geojson(resp: &SearchResponse) -> serde_json::Value {
    to_pelias_geojson_inner(resp, true)
}

fn to_pelias_geojson_inner(resp: &SearchResponse, is_autocomplete: bool) -> serde_json::Value {
    let features: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            let ver = build_verification(&resp.query, r, &[]);
            let mut props = serde_json::json!({
                "id": r.source_id,
                "gid": format!("{}:{}:{}", r.source.as_str(), r.layer.as_str(), r.source_id),
                "layer": r.layer.as_str(),
                "source": r.source.as_str(),
                "name": r.name,
                "label": r.label,
                "confidence": r.confidence,
                "score": r.score,
                "match_type": r.match_type,
                "match_level": r.match_level,
                "housenumber": r.housenumber,
                "unit": r.unit,
                "apn": r.apn,
                "components": ver.components,
                "matched_attributes": r.matched_attributes,
                "matched_tokens": r.matched_tokens,
                "unmatched_tokens": r.unmatched_tokens,
                "conflicting_tokens": r.conflicting_tokens,
            });
            if is_autocomplete {
                props["highlights"] =
                    serde_json::json!(compute_autocomplete_highlights(&resp.query, &r.label));
            } else {
                props["verification"] = serde_json::json!({
                    "status": ver.status,
                    "deliverable": ver.deliverable,
                    "precision": ver.precision,
                    "formatted_lines": ver.formatted_lines,
                    "corrections": ver.corrections,
                });
            }
            if let Some(pg) = &r.parcel_geometry {
                props["parcel_geometry"] = pg.clone();
            }
            if let Some(bb) = r.bbox {
                props["bbox"] = serde_json::json!(bb);
            }
            if let Some(poly) = &r.polygon {
                props["polygon"] = serde_json::json!(poly);
            }
            if let Some(g) = r.geometry.as_ref().or(r.parcel_geometry.as_ref()) {
                props["boundary_geometry"] = g.clone();
            }
            if let Some(z) = r.zoom {
                props["zoom"] = serde_json::json!(z);
            }
            serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [r.lon, r.lat]
                },
                "properties": props
            })
        })
        .collect();

    serde_json::json!({
        "geocoding": {
            "version": "0.2",
            "engine": {
                "name": "texspace",
                "version": env!("CARGO_PKG_VERSION")
            },
            "query": {
                "text": resp.query
            },
            "timings_ms": resp.timings
        },
        "type": "FeatureCollection",
        "features": features
    })
}

/// Convert a `SearchResponse` into a minimal, token-efficient JSON envelope tailored for AI agents
/// and LLM tool calls (omits verbose GeoJSON boilerplate and empty/null optional fields).
pub fn to_compact_search_json(resp: &SearchResponse) -> serde_json::Value {
    to_compact_search_json_inner(resp, false)
}

/// Convert an autocomplete `SearchResponse` into compact checkout-ready JSON with highlight spans & components.
pub fn to_compact_autocomplete_json(resp: &SearchResponse) -> serde_json::Value {
    to_compact_search_json_inner(resp, true)
}

fn to_compact_search_json_inner(resp: &SearchResponse, is_autocomplete: bool) -> serde_json::Value {
    let results: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            let ver = build_verification(&resp.query, r, &[]);
            let mut obj = serde_json::Map::new();
            obj.insert("label".into(), serde_json::json!(r.label));
            obj.insert("lat".into(), serde_json::json!((r.lat * 1e6).round() / 1e6));
            obj.insert("lon".into(), serde_json::json!((r.lon * 1e6).round() / 1e6));
            obj.insert("layer".into(), serde_json::json!(r.layer.as_str()));
            obj.insert("match_level".into(), serde_json::json!(r.match_level));
            obj.insert(
                "confidence".into(),
                serde_json::json!((r.confidence * 1000.0).round() / 1000.0),
            );
            if let Some(hn) = &r.housenumber {
                obj.insert("housenumber".into(), serde_json::json!(hn));
            }
            if let Some(u) = &r.unit {
                obj.insert("unit".into(), serde_json::json!(u));
            }
            if let Some(apn) = &r.apn {
                obj.insert("apn".into(), serde_json::json!(apn));
            }
            if let Some(bb) = r.bbox {
                obj.insert("bbox".into(), serde_json::json!(bb));
            }
            if let Some(poly) = &r.polygon {
                obj.insert("polygon".into(), serde_json::json!(poly));
            }
            if let Some(g) = r.geometry.as_ref().or(r.parcel_geometry.as_ref()) {
                obj.insert("geometry".into(), g.clone());
            }
            if let Some(z) = r.zoom {
                obj.insert("zoom".into(), serde_json::json!(z));
            }
            obj.insert("components".into(), serde_json::json!(ver.components));
            if is_autocomplete {
                obj.insert(
                    "highlights".into(),
                    serde_json::json!(compute_autocomplete_highlights(&resp.query, &r.label)),
                );
            } else {
                obj.insert("verification_status".into(), serde_json::json!(ver.status));
                obj.insert("deliverable".into(), serde_json::json!(ver.deliverable));
                if !ver.formatted_lines.is_empty() {
                    obj.insert("formatted_lines".into(), serde_json::json!(ver.formatted_lines));
                }
                if !ver.corrections.is_empty() {
                    obj.insert("corrections".into(), serde_json::json!(ver.corrections));
                }
            }
            if !r.matched_tokens.is_empty() {
                obj.insert("matched_tokens".into(), serde_json::json!(r.matched_tokens));
            }
            if !r.unmatched_tokens.is_empty() {
                obj.insert(
                    "unmatched_tokens".into(),
                    serde_json::json!(r.unmatched_tokens),
                );
            }
            if !r.conflicting_tokens.is_empty() {
                obj.insert(
                    "conflicting_tokens".into(),
                    serde_json::json!(r.conflicting_tokens),
                );
            }
            serde_json::Value::Object(obj)
        })
        .collect();

    let mut root = serde_json::json!({
        "query": resp.query,
        "ms": (resp.timings.total_ms * 100.0).round() / 100.0,
        "count": results.len(),
        "results": results,
    });
    if let Some(exp) = &resp.explain {
        root["routed_shards"] = serde_json::json!(exp.routed_shards);
    }
    root
}

/// Extract candidate APN/TMK/cadastral ID tokens from a raw query
/// (`"APN 7261-001"`, `"1-2-1-010:042"`, `"75104000AE0003"`, `"121010042"`).
///
/// Strict lexical guards prevent CJK addresses (whose ASCII digits would otherwise collapse into a
/// 6-digit number) and hyphenated street house-number ranges (`"156-292 Grattan St"`) from ever
/// hijacking forward geocoding as spurious parcel APN lookups.
pub(crate) fn extract_apn_candidates(raw_query: &str) -> Vec<String> {
    let raw_words: Vec<&str> = raw_query.split_whitespace().collect();
    if raw_words.is_empty() {
        return Vec::new();
    }
    let has_explicit_prefix = raw_words.iter().any(|w| {
        let lw = w
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        matches!(
            lw.as_str(),
            "apn"
                | "tmk"
                | "parcel"
                | "parcelle"
                | "bbl"
                | "ssl"
                | "pin"
                | "cadastre"
                | "cadastral"
                | "folio"
                | "ain"
        )
    });
    // Without an explicit APN/parcel prefix word, only treat short identifier queries (<= 3 tokens)
    // as potential bare APN lookups — never a full multi-token street address.
    if !has_explicit_prefix && raw_words.len() > 3 {
        return Vec::new();
    }

    let mut cands = Vec::new();
    for raw_tok in raw_words {
        let trimmed = raw_tok.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '#'));
        // Must be strictly ASCII identifier characters (rejects CJK/Cyrillic/etc. tokens).
        if trimmed.is_empty()
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'.' | b'/'))
        {
            continue;
        }
        // Without an explicit prefix, skip simple ascending house-number ranges like "156-292".
        if !has_explicit_prefix {
            if let Some((a, b)) = trimmed.split_once('-') {
                if !b.contains('-')
                    && a.len() <= 3
                    && b.len() <= 3
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
                {
                    if let (Ok(na), Ok(nb)) = (a.parse::<u32>(), b.parse::<u32>()) {
                        if nb > na {
                            continue;
                        }
                    }
                }
            }
        }
        let norm = normalize_apn(trimmed);
        let digit_count = norm.chars().filter(|c| c.is_ascii_digit()).count();
        // Global APNs / TMKs / cadastral IDs (US 7-10 digits, French 14-char INSEE IDs like
        // "75104000AE0003", Spanish 20-char Catastro refs): 6-20 alphanumeric chars with >= 5 digits
        // (and >= 7 chars when unprefixed without separators so random 6-digit numbers don't hijack).
        let min_len = if has_explicit_prefix || trimmed.contains(['-', ':']) {
            6
        } else {
            7
        };
        if (min_len..=20).contains(&norm.len()) && digit_count >= 5 && !cands.contains(&norm) {
            cands.push(norm);
        }
    }
    cands
}

/// Extract candidate APN/TMK tokens from the raw query (`"7261-001"`, `"1-2-1-010:042"`,
/// `"121010042"`) and perform exact index seeks in `parcels(apn_norm)`.
fn resolve_direct_apn_queries(
    reader: &IndexReader,
    raw_query: &str,
    tokens: &[String],
    interpretations: &[search::Interpretation],
    profile: RankingProfile,
) -> Result<Vec<SearchResult>> {
    let cands = extract_apn_candidates(raw_query);
    if cands.is_empty() {
        return Ok(Vec::new());
    }

    let top_focus = interpretations.first().map(|i| &i.focus);
    let profile_bonus = match profile {
        RankingProfile::RealEstate => 1.5,
        RankingProfile::Delivery => 0.4,
        _ => 0.0,
    };
    let mut out = Vec::new();
    for apn_norm in cands {
        for p in reader.lookup_parcels_by_apn(&apn_norm)? {
            let in_focus = match top_focus {
                Some(f) => cover_point(p.lat, p.lon, 150.0, 4).overlaps(f),
                None => true,
            };
            let score = (if in_focus { 10.6 } else { 8.5 }) + profile_bonus;
            let street_name = match p.street_entity_id {
                Some(sid) => reader
                    .fetch_entities_by_ids(&[sid])?
                    .into_iter()
                    .next()
                    .map(|e| e.name),
                None => None,
            };
            let name = match (p.from_number.as_str(), street_name.as_deref()) {
                (n, Some(st)) if !n.is_empty() => format!("{n} {st} (APN {})", p.apn_display),
                _ => format!("Parcel {}", p.apn_display),
            };
            let parcel_geometry = p
                .geometry
                .as_ref()
                .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
            out.push(SearchResult {
                entity_id: p.street_entity_id.unwrap_or(0),
                source: Source::Parcels,
                layer: Layer::Parcel,
                source_id: format!("parcel:{}:{}", p.parcel_id, p.apn_display),
                name: name.clone(),
                label: name,
                lat: p.lat,
                lon: p.lon,
                score,
                confidence: 0.99,
                match_type: "parcel_apn".to_string(),
                match_level: "parcel_apn".to_string(),
                housenumber: if p.from_number.is_empty() {
                    None
                } else {
                    Some(p.from_number)
                },
                unit: None,
                apn: Some(p.apn_display),
                parcel_geometry,
                matched_attributes: vec![apn_norm.clone()],
                matched_tokens: tokens.to_vec(),
                unmatched_tokens: Vec::new(),
                conflicting_tokens: Vec::new(),
                rank_features: None,
                bbox: None,
                polygon: None,
                geometry: None,
                zoom: None,
            });
        }
    }
    Ok(out)
}
