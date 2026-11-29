pub mod autocomplete;
pub mod gbdt_model;
pub mod ranker;
pub mod resolve;
pub mod reverse;
pub mod router;
pub mod search;
pub mod subsequence;

use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use texspace_index::IndexReader;
use texspace_ingest::parcels::normalize_apn;
use texspace_ingest::{Layer, Source};
use texspace_spatial::{cover_point, cover_rect, Footprint, S2Footprint};
use texspace_text::tokenize;

pub use autocomplete::execute_autocomplete;
pub use resolve::SearchResult;
pub use reverse::{
    execute_reverse, to_pelias_reverse_geojson, ReverseHierarchy, ReverseOptions, ReverseResponse,
    ReverseResult,
};
pub use router::TexspaceEngine;
pub use search::{Amr, SearchConfig};

#[derive(Clone, Debug, Default)]
pub struct QueryOptions {
    pub limit: usize,
    pub focus_point: Option<(f64, f64)>,
    /// Optional bounding box `(min_lat, min_lon, max_lat, max_lon)` used as `initial_focus`.
    pub boundary_rect: Option<(f64, f64, f64, f64)>,
    pub explain: bool,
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

    let tokens = tokenize(query);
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

    // 1. Subsequence Mapping -> candidate AMRs
    let t1 = Instant::now();
    let amrs = subsequence::map_subsequences(reader, &tokens, &opts.search_config)?;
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
    let mut results = resolve::resolve_and_rank(
        reader,
        &tokens,
        &amrs,
        &search_out.interpretations,
        opts.focus_point,
        opts.include_features,
        limit,
    )?;

    // 3b. Direct exact APN / Hawaii TMK lookup (e.g. "7261-001", "TMK 1-2-1-010:042 Honolulu").
    let apn_hits = resolve_direct_apn_queries(reader, query, &search_out.interpretations)?;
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
    let features: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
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
                "housenumber": r.housenumber,
                "apn": r.apn,
                "matched_attributes": r.matched_attributes,
            });
            if let Some(pg) = &r.parcel_geometry {
                props["parcel_geometry"] = pg.clone();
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
                "name": "texspace3",
                "version": "0.1.0"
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

/// Extract candidate APN/TMK tokens from a raw query (`"7261-001"`, `"1-2-1-010:042"`, `"121010042"`).
pub(crate) fn extract_apn_candidates(raw_query: &str) -> Vec<String> {
    let mut cands = Vec::new();
    for raw_tok in raw_query.split_whitespace() {
        let trimmed = raw_tok.trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')'));
        let norm = normalize_apn(trimmed);
        let digit_count = norm.chars().filter(|c| c.is_ascii_digit()).count();
        // APNs / TMKs are 6-12 alphanumeric chars with >= 5 digits (excludes 5-digit ZIP codes).
        if (6..=12).contains(&norm.len()) && digit_count >= 5 && !cands.contains(&norm) {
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
    interpretations: &[search::Interpretation],
) -> Result<Vec<SearchResult>> {
    let cands = extract_apn_candidates(raw_query);
    if cands.is_empty() {
        return Ok(Vec::new());
    }

    let top_focus = interpretations.first().map(|i| &i.focus);
    let mut out = Vec::new();
    for apn_norm in cands {
        for p in reader.lookup_parcels_by_apn(&apn_norm)? {
            let in_focus = match top_focus {
                Some(f) => cover_point(p.lat, p.lon, 150.0, 4).overlaps(f),
                None => true,
            };
            let score = if in_focus { 10.6 } else { 8.5 };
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
                housenumber: if p.from_number.is_empty() {
                    None
                } else {
                    Some(p.from_number)
                },
                apn: Some(p.apn_display),
                parcel_geometry,
                matched_attributes: vec![apn_norm.clone()],
                rank_features: None,
            });
        }
    }
    Ok(out)
}

#[allow(dead_code)]
fn _assert_reexports(_s: Source, _l: Layer) {}
