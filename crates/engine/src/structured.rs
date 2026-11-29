use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use texspace_text::{canonicalize_structured_unit, normalize_attribute, normalize_housenumber};

use crate::{
    ExplainTrace, QueryOptions, QueryTimingsMs, RankingProfile, SearchResult, TexspaceEngine,
};

/// Field-level structured geocoding request (Pelias `/v1/search/structured`-compatible plus APN & profile).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StructuredQuery {
    #[serde(default)]
    pub address: Option<String>,
    #[serde(default)]
    pub housenumber: Option<String>,
    #[serde(default)]
    pub street: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub neighbourhood: Option<String>,
    #[serde(default)]
    pub locality: Option<String>,
    #[serde(default)]
    pub county: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub postalcode: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub apn: Option<String>,
    #[serde(default)]
    pub profile: RankingProfile,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub focus_point: Option<(f64, f64)>,
    #[serde(default)]
    pub boundary_rect: Option<(f64, f64, f64, f64)>,
    #[serde(default)]
    pub explain: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StructuredResponse {
    pub canonical_query: String,
    /// Structured input fields whose values conflicted with the top resolved location
    /// (e.g. caller passed `locality="Oakland"` with `postalcode="94112"`).
    #[serde(default)]
    pub field_conflicts: Vec<String>,
    pub results: Vec<SearchResult>,
    pub timings: QueryTimingsMs,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explain: Option<ExplainTrace>,
}

/// Execute a structured field-level geocoding query with graceful messy-field fallback and
/// explicit field-concordance scoring & conflict reporting.
pub fn execute_structured(
    engine: &TexspaceEngine,
    q: &StructuredQuery,
) -> Result<StructuredResponse> {
    let t0 = Instant::now();
    let limit = if q.limit == 0 { 5 } else { q.limit };

    let canonical_query = assemble_canonical_query(q);
    if canonical_query.is_empty() {
        return Ok(StructuredResponse {
            canonical_query,
            field_conflicts: Vec::new(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let opts = QueryOptions {
        limit: (limit * 2).clamp(6, 30),
        focus_point: q.focus_point,
        boundary_rect: q.boundary_rect,
        explain: q.explain,
        profile: q.profile,
        ..QueryOptions::default()
    };

    let mut resp = engine.query(&canonical_query, &opts)?;

    // Apply structured field concordance boosts so candidates agreeing with explicit caller fields
    // win cleanly, while TEXSPACE still recovers automatically when a field was misplaced or wrong.
    let exp_hn = q
        .housenumber
        .as_deref()
        .map(normalize_housenumber)
        .filter(|s| !s.is_empty());
    let exp_zip = q
        .postalcode
        .as_deref()
        .map(|s| s.trim().chars().take(5).collect::<String>())
        .filter(|s| s.len() == 5 && s.chars().all(|c| c.is_ascii_digit()));
    let exp_loc = q
        .locality
        .as_deref()
        .map(normalize_attribute)
        .filter(|s| !s.is_empty());
    let exp_reg = q
        .region
        .as_deref()
        .map(normalize_attribute)
        .filter(|s| !s.is_empty());
    let exp_apn = q
        .apn
        .as_deref()
        .map(texspace_ingest::parcels::normalize_apn)
        .filter(|s| !s.is_empty());

    let exp_unit = q
        .unit
        .as_deref()
        .and_then(canonicalize_structured_unit);

    for cand in &mut resp.results {
        if cand.unit.is_none() {
            if let Some(u) = &exp_unit {
                if cand.housenumber.is_some() || u.starts_with("PO Box") {
                    cand.unit = Some(u.clone());
                }
            }
        }
        let lbl_norm = normalize_attribute(&cand.label);
        if let Some(hn) = &exp_hn {
            if let Some(ch) = &cand.housenumber {
                if normalize_housenumber(ch) == *hn {
                    cand.score += 0.55;
                } else {
                    cand.score -= 0.45;
                }
            }
        }
        if let Some(zip) = &exp_zip {
            if lbl_norm.contains(zip) || cand.matched_attributes.iter().any(|a| a == zip) {
                cand.score += 0.45;
            }
        }
        if let Some(loc) = &exp_loc {
            if lbl_norm.contains(loc) || cand.matched_attributes.iter().any(|a| a == loc) {
                cand.score += 0.35;
            }
        }
        if let Some(reg) = &exp_reg {
            if lbl_norm.split_whitespace().any(|t| t == reg)
                || cand.matched_attributes.iter().any(|a| a == reg)
            {
                cand.score += 0.20;
            }
        }
        if let Some(apn) = &exp_apn {
            if cand
                .apn
                .as_deref()
                .map(texspace_ingest::parcels::normalize_apn)
                .as_deref()
                == Some(apn.as_str())
            {
                cand.score += 1.25;
            }
        }
    }

    resp.results
        .sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    resp.results.truncate(limit);

    // Compute explicit field-level conflicts against the top resolved result.
    let mut field_conflicts = Vec::new();
    if let Some(top) = resp.results.first() {
        let lbl_norm = normalize_attribute(&top.label);
        if let Some(hn) = &exp_hn {
            let matched = top
                .housenumber
                .as_deref()
                .map(normalize_housenumber)
                .as_deref()
                == Some(hn.as_str());
            if !matched {
                field_conflicts.push("housenumber".to_string());
            }
        }
        if let Some(zip) = &exp_zip {
            let matched =
                lbl_norm.contains(zip) || top.matched_attributes.iter().any(|a| a == zip);
            if !matched {
                field_conflicts.push("postalcode".to_string());
            }
        }
        if let Some(loc) = &exp_loc {
            let matched =
                lbl_norm.contains(loc) || top.matched_attributes.iter().any(|a| a == loc);
            if !matched {
                field_conflicts.push("locality".to_string());
            }
        }
        if let Some(reg) = &exp_reg {
            let matched = lbl_norm.split_whitespace().any(|t| t == reg)
                || top.matched_attributes.iter().any(|a| a == reg);
            if !matched {
                field_conflicts.push("region".to_string());
            }
        }
    }

    let mut timings = resp.timings;
    timings.total_ms = t0.elapsed().as_secs_f64() * 1000.0;

    Ok(StructuredResponse {
        canonical_query,
        field_conflicts,
        results: resp.results,
        timings,
        explain: resp.explain,
    })
}

fn assemble_canonical_query(q: &StructuredQuery) -> String {
    let mut parts: Vec<String> = Vec::new();
    let push_clean = |parts: &mut Vec<String>, opt: &Option<String>| {
        if let Some(s) = opt {
            let t = s.trim();
            if !t.is_empty() {
                parts.push(t.to_string());
            }
        }
    };

    if let Some(apn) = q.apn.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(apn.to_string());
    } else if let Some(addr) = q.address.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(addr.to_string());
    } else {
        let mut line1 = Vec::new();
        push_clean(&mut line1, &q.housenumber);
        push_clean(&mut line1, &q.street);
        if !line1.is_empty() {
            parts.push(line1.join(" "));
        }
    }

    if let Some(u) = q.unit.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let low = u.to_ascii_lowercase();
        if low.starts_with("apt")
            || low.starts_with("ste")
            || low.starts_with("suite")
            || low.starts_with("unit")
            || low.starts_with('#')
        {
            parts.push(u.to_string());
        } else {
            parts.push(format!("Unit {u}"));
        }
    }

    push_clean(&mut parts, &q.neighbourhood);
    push_clean(&mut parts, &q.locality);
    push_clean(&mut parts, &q.county);
    push_clean(&mut parts, &q.region);
    push_clean(&mut parts, &q.postalcode);
    push_clean(&mut parts, &q.country);

    parts.join(", ")
}

/// Convert a `StructuredResponse` into a Pelias-compatible GeoJSON FeatureCollection.
pub fn to_pelias_structured_geojson(resp: &StructuredResponse) -> serde_json::Value {
    let sr = crate::SearchResponse {
        query: resp.canonical_query.clone(),
        results: resp.results.clone(),
        timings: resp.timings.clone(),
        explain: resp.explain.clone(),
    };
    let mut gj = crate::to_pelias_geojson(&sr);
    gj["geocoding"]["field_conflicts"] = serde_json::json!(resp.field_conflicts);
    gj
}

/// Convert a `StructuredResponse` into compact agent-friendly JSON.
pub fn to_compact_structured_json(resp: &StructuredResponse) -> serde_json::Value {
    let sr = crate::SearchResponse {
        query: resp.canonical_query.clone(),
        results: resp.results.clone(),
        timings: resp.timings.clone(),
        explain: resp.explain.clone(),
    };
    let mut compact = crate::to_compact_search_json(&sr);
    if !resp.field_conflicts.is_empty() {
        compact["field_conflicts"] = serde_json::json!(resp.field_conflicts);
    }
    compact
}
