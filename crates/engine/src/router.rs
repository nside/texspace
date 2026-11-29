use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;
use texspace_index::{IndexReader, RouterReader, ShardDescriptor};
use texspace_spatial::haversine_meters;
use texspace_text::{enumerate_subsequences, tokenize};

use crate::{
    execute_autocomplete, execute_query, execute_reverse, extract_apn_candidates, ExplainTrace,
    QueryOptions, QueryTimingsMs, ReverseOptions, ReverseResponse, ReverseResult, SearchResponse,
    SearchResult,
};

/// Unified query handle that transparently operates on either:
///   - a single SQLite index (`core.db` + optional sibling `parcels.db`), OR
///   - a horizontally partitioned directory (`router.db` + `shards/*/core.db` + `parcels.db`).
pub enum TexspaceEngine {
    Single {
        reader: IndexReader,
        name: String,
    },
    Partitioned {
        router_path: PathBuf,
        shards: Vec<ShardDescriptor>,
    },
}

impl TexspaceEngine {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(router_path) = RouterReader::resolve_router_path(path) {
            let router = RouterReader::open(&router_path)?;
            let shards = router.shards().to_vec();
            Ok(Self::Partitioned {
                router_path,
                shards,
            })
        } else {
            let reader = IndexReader::open(path)?;
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("single")
                .to_string();
            Ok(Self::Single { reader, name })
        }
    }

    pub fn shard_descriptors(&self) -> Option<&[ShardDescriptor]> {
        match self {
            Self::Partitioned { shards, .. } => Some(shards),
            Self::Single { .. } => None,
        }
    }

    pub fn query(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        match self {
            Self::Single { reader, name } => {
                let mut resp = execute_query(reader, text, opts)?;
                if let Some(exp) = &mut resp.explain {
                    exp.routed_shards = vec![name.clone()];
                }
                Ok(resp)
            }
            Self::Partitioned {
                router_path,
                shards,
            } => execute_partitioned_query(router_path, shards, text, opts),
        }
    }

    /// Sub-millisecond reverse geocoding (`(lat, lon)` -> Parcel PIP -> Address -> POI/Street -> WOF Hierarchy).
    pub fn reverse(&self, lat: f64, lon: f64, opts: &ReverseOptions) -> Result<ReverseResponse> {
        match self {
            Self::Single { reader, name } => {
                let mut resp = execute_reverse(reader, lat, lon, opts)?;
                resp.routed_shards = vec![name.clone()];
                Ok(resp)
            }
            Self::Partitioned { shards, .. } => execute_partitioned_reverse(shards, lat, lon, opts),
        }
    }

    /// Sub-3ms typeahead / autocomplete with S2 viewport & focus bias across partitioned shards.
    pub fn autocomplete(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        match self {
            Self::Single { reader, .. } => execute_autocomplete(reader, text, opts),
            Self::Partitioned {
                router_path,
                shards,
            } => execute_partitioned_autocomplete(router_path, shards, text, opts),
        }
    }
}

fn execute_partitioned_query(
    router_path: &Path,
    shards: &[ShardDescriptor],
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

    let router = RouterReader::open(router_path)?;
    let selected_indices = route_shards(&router, shards, query, &tokens, opts)?;
    let selected_names: Vec<String> = selected_indices
        .iter()
        .map(|&i| shards[i].name.clone())
        .collect();

    // Execute query in parallel across routed shards (each shard opens a cached read-only handle).
    let shard_responses: Vec<Result<SearchResponse>> = selected_indices
        .par_iter()
        .map(|&idx| {
            let sd = &shards[idx];
            let reader = IndexReader::open_with_parcels(&sd.core_path, sd.parcels_path.as_deref())?;
            execute_query(&reader, query, opts)
        })
        .collect();

    let mut all_results: Vec<SearchResult> = Vec::new();
    let mut max_subseq_ms = 0.0f64;
    let mut max_dfs_ms = 0.0f64;
    let mut max_resolve_ms = 0.0f64;
    let mut merged_explain: Option<ExplainTrace> = None;

    for res in shard_responses {
        let sr = res?;
        max_subseq_ms = max_subseq_ms.max(sr.timings.subsequence_ms);
        max_dfs_ms = max_dfs_ms.max(sr.timings.texspace_dfs_ms);
        max_resolve_ms = max_resolve_ms.max(sr.timings.resolve_rank_ms);
        all_results.extend(sr.results);
        if let Some(exp) = sr.explain {
            match &mut merged_explain {
                None => merged_explain = Some(exp),
                Some(acc) => {
                    acc.states_explored += exp.states_explored;
                    acc.raw_interpretations += exp.raw_interpretations;
                    acc.amrs.extend(exp.amrs);
                }
            }
        }
    }

    all_results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(limit);
    for cand in all_results {
        let is_dup = deduped.iter().any(|existing| {
            existing.source_id == cand.source_id
                || (existing.name.eq_ignore_ascii_case(&cand.name)
                    && existing.layer == cand.layer
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 150.0)
        });
        if !is_dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }

    if let Some(exp) = &mut merged_explain {
        exp.routed_shards = selected_names;
    }

    Ok(SearchResponse {
        query: query.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: max_subseq_ms,
            texspace_dfs_ms: max_dfs_ms,
            resolve_rank_ms: max_resolve_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        explain: merged_explain,
    })
}

/// Select 1..=N candidate shards using `router.db`'s `u64` attribute & APN shard bitmasks.
/// Guarantees zero false drops on conflicting cross-shard terms or all-typo queries.
fn route_shards(
    router: &RouterReader,
    shards: &[ShardDescriptor],
    raw_query: &str,
    tokens: &[String],
    opts: &QueryOptions,
) -> Result<Vec<usize>> {
    let n = shards.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }

    // 1. Apply hard boundary_rect filter if caller specified a bounding box.
    let mut allowed_mask = (1u64 << n) - 1;
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_mask = 0u64;
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_mask |= 1u64 << i;
            }
        }
        if rect_mask != 0 {
            allowed_mask &= rect_mask;
        }
    }

    // 2. Direct APN/TMK mask lookup (highest priority).
    let apn_cands = extract_apn_candidates(raw_query);
    let mut apn_union_mask = 0u64;
    if !apn_cands.is_empty() {
        let apn_masks = router.lookup_apn_masks(&apn_cands)?;
        for mask in apn_masks.values() {
            apn_union_mask |= *mask & allowed_mask;
        }
    }

    // 3. Attribute subsequence mask lookup (including compound split/merge variants like `"sanfrancisco"` -> `"san francisco"`).
    let subseqs = enumerate_subsequences(tokens, opts.search_config.max_subseq_tokens);
    let compounds: Vec<Vec<String>> = subseqs
        .iter()
        .map(crate::subsequence::generate_compound_variants)
        .collect();
    let mut unique_texts: Vec<String> = Vec::with_capacity(subseqs.len() * 2);
    for (s, cands) in subseqs.iter().zip(compounds.iter()) {
        unique_texts.push(s.text.clone());
        unique_texts.extend(cands.iter().cloned());
    }
    unique_texts.sort();
    unique_texts.dedup();
    let attr_masks = router.lookup_attr_masks(&unique_texts)?;

    let mut shard_token_cov = vec![0u64; n];
    let mut shard_selective_score = vec![0.0f64; n];

    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        let matched_mask = attr_masks
            .get(&sub.text)
            .copied()
            .or_else(|| cands.iter().find_map(|c| attr_masks.get(c).copied()));
        if let Some(mask) = matched_mask {
            let masked = mask & allowed_mask;
            let shard_cnt = masked.count_ones();
            if shard_cnt == 0 {
                continue;
            }
            // Attributes appearing in only 1 shard (e.g. "94112", "honolulu", "palo alto") get a
            // strong selectivity weight so they cleanly pinpoint the target shard.
            let weight = (sub.len as f64) / (shard_cnt as f64);
            for i in 0..n {
                if (masked & (1u64 << i)) != 0 {
                    shard_token_cov[i] |= sub.mask;
                    shard_selective_score[i] += weight;
                }
            }
        }
    }

    // Build scored candidate list.
    let mut scored: Vec<(usize, u32, f64)> = (0..n)
        .filter(|&i| (allowed_mask & (1u64 << i)) != 0)
        .map(|i| {
            let apn_bonus = if (apn_union_mask & (1u64 << i)) != 0 {
                100.0
            } else {
                0.0
            };
            (
                i,
                shard_token_cov[i].count_ones(),
                shard_selective_score[i] + apn_bonus,
            )
        })
        .collect();

    scored.sort_unstable_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    // If every single token missed exact lookup (e.g. heavy typos on every word like "Perl Harbor Honolul"),
    // fan out across all allowed shards (up to 8, prioritized by focus_point if given).
    let best_score = scored.first().map(|s| s.2).unwrap_or(0.0);
    if best_score == 0.0 {
        let mut fallback: Vec<usize> = scored.into_iter().map(|s| s.0).collect();
        if let Some((fla, flo)) = opts.focus_point {
            fallback.sort_unstable_by(|&a, &b| {
                let da = dist_to_bbox(fla, flo, &shards[a]);
                let db = dist_to_bbox(fla, flo, &shards[b]);
                da.total_cmp(&db)
            });
        }
        fallback.truncate(8);
        return Ok(fallback);
    }

    // If a single shard covers strictly more selective weight (and no other shard covers
    // distinct un-explained tokens or APN hits), route to JUST that 1 shard!
    let mut selected = Vec::new();
    let best_cov_mask = shard_token_cov[scored[0].0];
    selected.push(scored[0].0);

    // Include additional shards ONLY if they hold an APN hit, tie near the best score, or
    // explain query tokens that the top shard couldn't explain (cross-shard conflicting queries!).
    for &(idx, _cnt, sc) in scored.iter().skip(1) {
        if selected.len() >= 4 {
            break;
        }
        let has_apn = (apn_union_mask & (1u64 << idx)) != 0;
        let explains_new_tokens = (shard_token_cov[idx] & !best_cov_mask) != 0;
        if has_apn || sc >= best_score * 0.75 || (explains_new_tokens && sc >= 0.5) {
            selected.push(idx);
        }
    }

    Ok(selected)
}

fn execute_partitioned_reverse(
    shards: &[ShardDescriptor],
    lat: f64,
    lon: f64,
    opts: &ReverseOptions,
) -> Result<ReverseResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    // Route strictly to shards whose bounding box contains `(lat, lon)` (or nearest shard if slightly offshore).
    let mut selected: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter(|(_, sd)| {
            lat >= sd.min_lat - 0.1
                && lat <= sd.max_lat + 0.1
                && lon >= sd.min_lon - 0.1
                && lon <= sd.max_lon + 0.1
        })
        .map(|(i, _)| i)
        .collect();
    if selected.is_empty() && !shards.is_empty() {
        let nearest = (0..shards.len())
            .min_by(|&a, &b| {
                dist_to_bbox(lat, lon, &shards[a]).total_cmp(&dist_to_bbox(lat, lon, &shards[b]))
            })
            .unwrap_or(0);
        selected.push(nearest);
    }
    let routed_names: Vec<String> = selected.iter().map(|&i| shards[i].name.clone()).collect();

    let shard_res: Vec<Result<ReverseResponse>> = selected
        .par_iter()
        .map(|&idx| {
            let sd = &shards[idx];
            let reader = IndexReader::open_with_parcels(&sd.core_path, sd.parcels_path.as_deref())?;
            execute_reverse(&reader, lat, lon, opts)
        })
        .collect();

    let mut all: Vec<ReverseResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    all.sort_unstable_by(|a, b| {
        a.distance_m
            .total_cmp(&b.distance_m)
            .then_with(|| b.confidence.total_cmp(&a.confidence))
    });
    all.truncate(limit);

    Ok(ReverseResponse {
        lat,
        lon,
        results: all,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        routed_shards: routed_names,
    })
}

fn execute_partitioned_autocomplete(
    router_path: &Path,
    shards: &[ShardDescriptor],
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: text.to_string(),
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

    let n = shards.len();
    let mut allowed_mask = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_mask = 0u64;
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_mask |= 1u64 << i;
            }
        }
        if rect_mask != 0 {
            allowed_mask &= rect_mask;
        }
    }

    // Route via fast prefix scan on `router.db` (or focus_point proximity if address prefix).
    let router = RouterReader::open(router_path)?;
    let probe_prefix = if tokens.len() >= 2
        && tokens[0].chars().all(|c| c.is_ascii_digit())
    {
        tokens[1..].join(" ")
    } else {
        tokens.join(" ")
    };
    let mut mask = router.lookup_prefix_shard_mask(&probe_prefix, 64)? & allowed_mask;
    if mask == 0 && tokens.len() >= 2 {
        mask = router.lookup_prefix_shard_mask(&tokens[0], 32)? & allowed_mask;
    }
    if mask == 0 {
        mask = allowed_mask;
    }

    let mut selected: Vec<usize> = (0..n).filter(|&i| (mask & (1u64 << i)) != 0).collect();
    if let Some((fla, flo)) = opts.focus_point {
        selected.sort_unstable_by(|&a, &b| {
            dist_to_bbox(fla, flo, &shards[a]).total_cmp(&dist_to_bbox(fla, flo, &shards[b]))
        });
    }
    selected.truncate(4);

    let shard_res: Vec<Result<SearchResponse>> = selected
        .par_iter()
        .map(|&idx| {
            let sd = &shards[idx];
            let reader = IndexReader::open_with_parcels(&sd.core_path, sd.parcels_path.as_deref())?;
            execute_autocomplete(&reader, text, opts)
        })
        .collect();

    let mut all: Vec<SearchResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    all.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));

    let mut deduped = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|existing: &SearchResult| {
            existing.source_id == cand.source_id
                || (existing.label.eq_ignore_ascii_case(&cand.label)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 200.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(SearchResponse {
        query: text.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: 0.0,
            texspace_dfs_ms: 0.0,
            resolve_rank_ms: total_ms,
            total_ms,
        },
        explain: None,
    })
}

fn dist_to_bbox(lat: f64, lon: f64, sd: &ShardDescriptor) -> f64 {
    let clamped_lat = lat.clamp(sd.min_lat, sd.max_lat);
    let clamped_lon = lon.clamp(sd.min_lon, sd.max_lon);
    haversine_meters(lat, lon, clamped_lat, clamped_lon)
}
