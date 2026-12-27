//! Sans-I/O structured field geocoding (`step_structured`) with per-field concordance
//! scoring and explicit `field_matches` / `field_conflicts` diagnostics.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use texspace_text::query_parse::{compact_postcode, postcode_concordance, PostcodeConcordance};
use texspace_text::{normalize_attribute, normalize_housenumber};

use super::cache::TxgCache;
use super::search::step_search;
use super::types::*;

/// Structured postal/geographic field input for serverless TXG geocoding.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TxgStructuredQuery {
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
    pub postcode: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
}

impl TxgStructuredQuery {
    /// Compose a clean canonical free-text string for TXG search routing & candidate generation.
    pub fn compose(&self) -> String {
        fn clean(v: &Option<String>) -> Option<&str> {
            v.as_deref().map(str::trim).filter(|s| !s.is_empty())
        }
        let mut line1 = Vec::new();
        if let Some(hn) = clean(&self.housenumber) {
            line1.push(hn);
        }
        if let Some(st) = clean(&self.street) {
            line1.push(st);
        }
        if let Some(u) = clean(&self.unit) {
            line1.push(u);
        }
        let mut parts: Vec<String> = Vec::new();
        if !line1.is_empty() {
            parts.push(line1.join(" "));
        }
        for f in [
            clean(&self.neighbourhood),
            clean(&self.locality),
            clean(&self.county),
            clean(&self.region),
            clean(&self.postcode),
            clean(&self.country),
        ]
        .into_iter()
        .flatten()
        {
            parts.push(f.to_string());
        }
        parts.join(", ")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgStructuredHit {
    #[serde(flatten)]
    pub hit: TxgHit,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_matches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub field_conflicts: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TxgStructuredResponse {
    pub query: TxgStructuredQuery,
    pub composed_query: String,
    pub count: usize,
    pub results: Vec<TxgStructuredHit>,
    pub range_stats: RangeStats,
}

/// Advance a Sans-I/O structured geocoding query with per-field concordance scoring.
pub fn step_structured(
    target: &TxgTarget,
    cache: &mut TxgCache,
    sq: &TxgStructuredQuery,
    opts: &TxgQueryOptions,
) -> Result<Step<TxgStructuredResponse>> {
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let composed = sq.compose();
    if composed.is_empty() {
        return Ok(Step::Done(TxgStructuredResponse {
            query: sq.clone(),
            composed_query: composed,
            count: 0,
            results: Vec::new(),
            range_stats: cache.take_query_stats(),
        }));
    }

    let search_opts = TxgQueryOptions {
        limit: limit.max(6),
        focus_lat: opts.focus_lat,
        focus_lon: opts.focus_lon,
    };
    let resp = match step_search(target, cache, &composed, &search_opts)? {
        Step::NeedRanges(reqs) => return Ok(Step::NeedRanges(reqs)),
        Step::Done(r) => r,
    };

    let clean = |v: &Option<String>| -> Option<String> {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    let q_hn = clean(&sq.housenumber).map(|s| normalize_housenumber(&s));
    let q_st = clean(&sq.street).map(|s| normalize_attribute(&s));
    let q_nb = clean(&sq.neighbourhood).map(|s| normalize_attribute(&s));
    let q_loc = clean(&sq.locality).map(|s| normalize_attribute(&s));
    let q_reg = clean(&sq.region).map(|s| normalize_attribute(&s));
    let q_pc = clean(&sq.postcode).map(|s| compact_postcode(&s));
    let q_co = clean(&sq.country).map(|s| normalize_attribute(&s));

    let mut ranked: Vec<TxgStructuredHit> = resp
        .results
        .into_iter()
        .map(|mut hit| {
            let mut adj = 0.0f64;
            let mut matches = Vec::new();
            let mut conflicts = Vec::new();
            let comps = hit.components.as_ref();

            if let Some(ref hn) = q_hn {
                let got = hit
                    .housenumber
                    .as_deref()
                    .or_else(|| comps.and_then(|c| c.housenumber.as_deref()))
                    .map(normalize_housenumber);
                match got {
                    Some(g) if g == *hn => {
                        adj += 1.2;
                        matches.push("housenumber".to_string());
                    }
                    Some(_) => {
                        adj -= 2.0;
                        conflicts.push("housenumber".to_string());
                    }
                    None => {
                        adj -= 0.8;
                        conflicts.push("housenumber".to_string());
                    }
                }
            }

            if let Some(ref st) = q_st {
                let got = comps
                    .and_then(|c| c.street.as_deref())
                    .map(normalize_attribute)
                    .unwrap_or_else(|| normalize_attribute(&hit.name));
                if !got.is_empty() && (got == *st || got.contains(st.as_str()) || st.contains(got.as_str())) {
                    adj += 1.0;
                    matches.push("street".to_string());
                } else {
                    adj -= 1.2;
                    conflicts.push("street".to_string());
                }
            }

            if let Some(ref nb) = q_nb {
                if let Some(got) = comps.and_then(|c| c.neighbourhood.as_deref()).map(normalize_attribute) {
                    if got == *nb || got.contains(nb.as_str()) {
                        adj += 0.6;
                        matches.push("neighbourhood".to_string());
                    }
                }
            }

            if let Some(ref loc) = q_loc {
                if let Some(got) = comps.and_then(|c| c.locality.as_deref()).map(normalize_attribute) {
                    let code_match = texspace_text::metro_code_component_names(loc)
                        .iter()
                        .any(|exp| got == *exp || got.contains(*exp));
                    if got == *loc || got.contains(loc.as_str()) || loc.contains(got.as_str()) || code_match {
                        adj += 1.2;
                        matches.push("locality".to_string());
                    } else {
                        adj -= 1.4;
                        conflicts.push("locality".to_string());
                    }
                }
            }

            if let Some(ref reg) = q_reg {
                if let Some(got) = comps.and_then(|c| c.region.as_deref()).map(normalize_attribute) {
                    let code_match = texspace_text::metro_code_component_names(reg)
                        .iter()
                        .any(|exp| got == *exp || got.contains(*exp));
                    if got == *reg || got.contains(reg.as_str()) || reg.len() == 2 || code_match {
                        adj += 0.6;
                        matches.push("region".to_string());
                    } else {
                        adj -= 0.9;
                        conflicts.push("region".to_string());
                    }
                }
            }

            if let Some(ref pc) = q_pc {
                if let Some(got) = hit
                    .postcode
                    .as_deref()
                    .or_else(|| comps.and_then(|c| c.postcode.as_deref()))
                {
                    match postcode_concordance(got, std::slice::from_ref(pc)) {
                        PostcodeConcordance::Exact => {
                            adj += 1.6;
                            matches.push("postcode".to_string());
                        }
                        PostcodeConcordance::SamePrefix => {
                            matches.push("postcode_prefix".to_string());
                        }
                        PostcodeConcordance::Conflict => {
                            adj -= 2.2;
                            conflicts.push("postcode".to_string());
                        }
                        PostcodeConcordance::Unknown => {}
                    }
                }
            }

            if let Some(ref co) = q_co {
                if let Some(got) = comps.and_then(|c| c.country.as_deref()).map(normalize_attribute) {
                    let code_match = texspace_text::metro_code_component_names(co)
                        .iter()
                        .any(|exp| got == *exp || got.contains(*exp));
                    if got == *co || got.contains(co.as_str()) || co.len() == 2 || code_match {
                        adj += 0.5;
                        matches.push("country".to_string());
                    } else {
                        adj -= 1.0;
                        conflicts.push("country".to_string());
                    }
                }
            }

            hit.score = ((hit.score + adj) * 1000.0).round() / 1000.0;
            if !conflicts.is_empty() {
                hit.confidence = (hit.confidence - (conflicts.len() as f64) * 0.12).clamp(0.10, 0.99);
            }
            TxgStructuredHit {
                hit,
                field_matches: matches,
                field_conflicts: conflicts,
            }
        })
        .collect();

    ranked.sort_by(|a, b| b.hit.score.total_cmp(&a.hit.score));
    ranked.truncate(limit);

    Ok(Step::Done(TxgStructuredResponse {
        query: sq.clone(),
        composed_query: composed,
        count: ranked.len(),
        results: ranked,
        range_stats: resp.range_stats,
    }))
}
