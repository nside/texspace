//! Parallel fan-out execution across partitioned global shards and multi-pack bundles.

use std::path::Path;
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;
use roaring::RoaringBitmap;
use texspace_index::ShardDescriptor;
use texspace_spatial::haversine_meters;
use texspace_text::tokenize;

use crate::{
    execute_autocomplete, execute_query, execute_reverse, ExplainTrace, QueryOptions,
    QueryTimingsMs, ReverseOptions, ReverseResponse, ReverseResult, SearchResponse, SearchResult,
};
use super::merge::{merge_and_dedupe_autocomplete, merge_and_dedupe_results};
use super::pool::{with_cached_reader_budget, with_cached_router};
use super::shard_select::{dist_to_bbox, route_shards};

pub(super) fn execute_partitioned_query(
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

    let selected_indices = with_cached_router(router_path, |router| {
        route_shards(router, shards, query, &tokens, opts)
    })?;
    let selected_names: Vec<String> = selected_indices
        .iter()
        .map(|&i| shards[i].name.clone())
        .collect();

    // Execute query in parallel across routed shards (fast-path single shard avoids rayon dispatch overhead).
    // Always fetch at least 8 candidates per shard BEFORE cross-shard / intra-shard geographic
    // grounding guards run so `limit=1` is strictly consistent with `limit=5` (prevents a dropped-city
    // address from hiding the true city/postcode fallback when `limit=1`!).
    let mut shard_opts = opts.clone();
    shard_opts.limit = opts.limit.max(8);
    let compact_budget = shards.len() > 8;
    let in_rayon_worker = rayon::current_thread_index().is_some();
    let shard_responses: Vec<Result<SearchResponse>> = if selected_indices.len() == 1 || in_rayon_worker {
        selected_indices
            .iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_query(reader, query, &shard_opts),
                )
            })
            .collect()
    } else {
        selected_indices
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_query(reader, query, &shard_opts),
                )
            })
            .collect()
    };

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

    let deduped = merge_and_dedupe_results(all_results, limit);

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


pub(super) fn execute_partitioned_reverse(
    shards: &[ShardDescriptor],
    lat: f64,
    lon: f64,
    opts: &ReverseOptions,
) -> Result<ReverseResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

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

    let compact_budget = shards.len() > 8;
    let shard_res: Vec<Result<ReverseResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader_budget(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            compact_budget,
            |reader| execute_reverse(reader, lat, lon, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_reverse(reader, lat, lon, opts),
                )
            })
            .collect()
    };

    let mut all: Vec<ReverseResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let hierarchy_richness = |r: &ReverseResult| -> u8 {
        u8::from(r.hierarchy.country.is_some()) * 2
            + u8::from(r.hierarchy.region.is_some()) * 2
            + u8::from(r.hierarchy.postalcode.is_some())
            + u8::from(r.hierarchy.locality.is_some())
            + u8::from(r.hierarchy.macrohood.is_some())
            + u8::from(r.hierarchy.neighbourhood.is_some())
    };
    let reverse_sort_key = |r: &ReverseResult| -> (u8, f64) {
        let actual_d = haversine_meters(lat, lon, r.lat, r.lon);
        match r.match_type.as_str() {
            "parcel" => {
                let has_situs = r.housenumber.is_some();
                if has_situs && r.distance_m <= 0.1 && actual_d <= 25.0 {
                    (1, actual_d * 0.75)
                } else if has_situs && actual_d <= 60.0 {
                    (1, actual_d)
                } else {
                    (2, actual_d)
                }
            }
            "address" if actual_d <= 60.0 => (1, actual_d),
            "poi" if actual_d <= 25.0 => (1, actual_d + 3.0),
            "poi" if actual_d <= 60.0 => (2, actual_d),
            "address" | "poi" => (3, actual_d),
            "street" => (4, actual_d),
            _ => (5, actual_d),
        }
    };
    all.sort_unstable_by(|a, b| {
        let (ta, da) = reverse_sort_key(a);
        let (tb, db) = reverse_sort_key(b);
        ta.cmp(&tb)
            .then_with(|| da.total_cmp(&db))
            .then_with(|| hierarchy_richness(b).cmp(&hierarchy_richness(a)))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
    });
    let mut deduped: Vec<ReverseResult> = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|e| {
            e.source_id == cand.source_id
                || (e.name.eq_ignore_ascii_case(&cand.name)
                    && haversine_meters(e.lat, e.lon, cand.lat, cand.lon) < 50.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }

    Ok(ReverseResponse {
        lat,
        lon,
        results: deduped,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        routed_shards: routed_names,
    })
}

pub(super) fn execute_partitioned_autocomplete(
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
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    let is_leading_hn = tokens.len() >= 2 && tokens[0].chars().all(|c| c.is_ascii_digit());
    let comma_admin = if is_leading_hn {
        None
    } else {
        texspace_text::split_comma_admin_prefix(text)
    };
    let (probe_prefix, ctx_prefix) = if is_leading_hn {
        crate::autocomplete::split_street_and_context_prefix(&tokens[1..])
    } else if let Some((ref place_p, ref admin_p)) = comma_admin {
        (place_p.clone(), Some(admin_p.clone()))
    } else {
        (tokens.join(" "), None)
    };
    let probe_variants = texspace_text::expand_autocomplete_prefix_variants(&probe_prefix);

    let (matched, shard_hints) = with_cached_router(router_path, |router| {
        let mut bm = RoaringBitmap::new();
        let mut hints: std::collections::HashMap<u32, u8> = std::collections::HashMap::new();
        for pv in &probe_variants {
            let (v_bm, v_hints) = router.lookup_prefix_shards_with_hints(pv, 64)?;
            bm |= v_bm & &allowed;
            for (sid, pop) in v_hints {
                hints
                    .entry(sid)
                    .and_modify(|p| {
                        if pop > *p {
                            *p = pop;
                        }
                    })
                    .or_insert(pop);
            }
        }
        if let Some(ref ctx) = ctx_prefix
            && !ctx.is_empty()
        {
            let (ctx_bm_raw, ctx_hints) = router.lookup_prefix_shards_with_hints(ctx, 64)?;
            let ctx_bm = ctx_bm_raw & &allowed;
            if !ctx_bm.is_empty() {
                let inter = &bm & &ctx_bm;
                if !inter.is_empty() {
                    bm = inter;
                    for (sid, pop) in ctx_hints {
                        hints
                            .entry(sid)
                            .and_modify(|p| {
                                if pop > *p {
                                    *p = pop;
                                }
                            })
                            .or_insert(pop);
                    }
                } else if bm.is_empty() {
                    bm = ctx_bm;
                }
            }
        }
        if bm.is_empty() && tokens.len() >= 2 && !is_leading_hn {
            let (fb_bm, fb_hints) = router.lookup_prefix_shards_with_hints(&tokens[0], 32)?;
            bm = fb_bm & &allowed;
            for (sid, pop) in fb_hints {
                hints.entry(sid).or_insert(pop);
            }
        }
        if bm.is_empty() {
            bm = allowed.clone();
        }
        Ok((bm, hints))
    })?;

    let mut selected: Vec<usize> = matched
        .iter()
        .map(|sid| sid as usize)
        .filter(|&i| i < n)
        .collect();
    if let Some((fla, flo)) = opts.focus_point {
        // Always include the user's enclosing viewport shard(s) so short focused prefixes
        // (`"233 "`, `"10 D"`, `"233 S"`) never get starved by 64 unrelated alphabetical prefix shards.
        let mut focus_shards: Vec<usize> = (0..n)
            .filter(|&i| allowed.contains(i as u32) && dist_to_bbox(fla, flo, &shards[i]) <= 1e-6)
            .collect();
        focus_shards.sort_unstable_by(|&a, &b| {
            let aa = (shards[a].max_lat - shards[a].min_lat).abs()
                * (shards[a].max_lon - shards[a].min_lon).abs();
            let ba = (shards[b].max_lat - shards[b].min_lat).abs()
                * (shards[b].max_lon - shards[b].min_lon).abs();
            aa.total_cmp(&ba)
        });
        for fs in focus_shards.into_iter().take(2) {
            if !selected.contains(&fs) {
                selected.push(fs);
            }
        }
        selected.sort_unstable_by(|&a, &b| {
            dist_to_bbox(fla, flo, &shards[a])
                .total_cmp(&dist_to_bbox(fla, flo, &shards[b]))
                .then_with(|| {
                    let aa = (shards[a].max_lat - shards[a].min_lat).abs()
                        * (shards[a].max_lon - shards[a].min_lon).abs();
                    let ba = (shards[b].max_lat - shards[b].min_lat).abs()
                        * (shards[b].max_lon - shards[b].min_lon).abs();
                    aa.total_cmp(&ba)
                })
        });
        selected.truncate(4);
    } else {
        // Unfocused global typeahead: rank candidate shards by router admin prominence hints
        // first, then mild area-adjusted shard scale (`entities / area^0.25`) so both compact
        // metro shards (`gb_lon`, `us_ny`, `nl_nl`) AND large high-population state/country shards
        // (`us_tx`, `us_ca`, `au_vic`, `ca_bc`, `br_sp`) rank at the top!
        let shard_scale = |i: usize| -> f64 {
            let sd = &shards[i];
            let area = ((sd.max_lat - sd.min_lat).abs() * (sd.max_lon - sd.min_lon).abs()).max(0.05);
            (sd.entities as f64) / area.powf(0.25)
        };
        selected.sort_unstable_by(|&a, &b| {
            let ha = shard_hints.get(&(a as u32)).copied().unwrap_or(0);
            let hb = shard_hints.get(&(b as u32)).copied().unwrap_or(0);
            hb.cmp(&ha)
                .then_with(|| shard_scale(b).total_cmp(&shard_scale(a)))
                .then_with(|| shards[b].entities.cmp(&shards[a].entities))
        });
        selected.truncate(20);
    }

    let compact_budget = shards.len() > 8;
    let shard_res: Vec<Result<SearchResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader_budget(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            compact_budget,
            |reader| execute_autocomplete(reader, text, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader_budget(
                    &sd.core_path,
                    sd.parcels_path.as_deref(),
                    compact_budget,
                    |reader| execute_autocomplete(reader, text, opts),
                )
            })
            .collect()
    };

    let mut all: Vec<SearchResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let deduped = merge_and_dedupe_autocomplete(all, limit);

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

pub(super) fn execute_multipack_query(
    shards: &[ShardDescriptor],
    query: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t_total = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let selected: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter(|(_, sd)| {
            if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
                sd.max_lat >= min_la
                    && sd.min_lat <= max_la
                    && sd.max_lon >= min_lo
                    && sd.min_lon <= max_lo
            } else {
                true
            }
        })
        .map(|(i, _)| i)
        .collect();

    let shard_results: Vec<Result<(String, SearchResponse)>> = selected
        .par_iter()
        .map(|&idx| {
            let sd = &shards[idx];
            with_cached_reader_budget(&sd.core_path, None, true, |reader| {
                let resp = execute_query(reader, query, opts)?;
                Ok((sd.name.clone(), resp))
            })
        })
        .collect();

    let mut all_hits: Vec<SearchResult> = Vec::new();
    let mut routed_names: Vec<String> = Vec::with_capacity(selected.len());
    let mut subseq_ms = 0.0f64;
    let mut dfs_ms = 0.0f64;
    let mut rank_ms = 0.0f64;
    let mut states = 0usize;
    let mut raw_interps = 0usize;
    let mut amrs = Vec::new();

    for res in shard_results {
        let (sname, sr) = res?;
        routed_names.push(sname);
        subseq_ms = subseq_ms.max(sr.timings.subsequence_ms);
        dfs_ms = dfs_ms.max(sr.timings.texspace_dfs_ms);
        rank_ms = rank_ms.max(sr.timings.resolve_rank_ms);
        if let Some(exp) = sr.explain {
            states += exp.states_explored;
            raw_interps += exp.raw_interpretations;
            amrs.extend(exp.amrs);
        }
        all_hits.extend(sr.results);
    }

    let results = merge_and_dedupe_results(all_hits, limit);
    let total_ms = t_total.elapsed().as_secs_f64() * 1000.0;

    Ok(SearchResponse {
        query: query.to_string(),
        results,
        timings: QueryTimingsMs {
            subsequence_ms: subseq_ms,
            texspace_dfs_ms: dfs_ms,
            resolve_rank_ms: rank_ms,
            total_ms,
        },
        explain: if opts.explain {
            Some(ExplainTrace {
                routed_shards: routed_names,
                tokens: tokenize(query),
                states_explored: states,
                raw_interpretations: raw_interps,
                amrs,
            })
        } else {
            None
        },
    })
}

pub(super) fn execute_multipack_autocomplete(
    shards: &[ShardDescriptor],
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let shard_res: Vec<Result<SearchResponse>> = shards
        .par_iter()
        .map(|sd| {
            with_cached_reader_budget(&sd.core_path, None, true, |reader| {
                execute_autocomplete(reader, text, opts)
            })
        })
        .collect();
    let mut all = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let deduped = merge_and_dedupe_autocomplete(all, limit);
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

