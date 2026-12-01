use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use texspace_engine::{QueryOptions, TexspaceEngine};
use texspace_spatial::haversine_meters;
use texspace_txg::{
    run_sync, step_search, FileRangeSource, TxgCache, TxgQueryOptions, TxgTarget,
};

pub fn is_txg_path(p: &Path) -> bool {
    p.join("router.txg").is_file()
        || p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("txg"))
}

struct EvalHit {
    lat: f64,
    lon: f64,
    label: String,
    match_type: String,
}

struct EvalRunResult {
    results: Vec<EvalHit>,
    total_ms: f64,
    dfs_ms: f64,
    rtt_rounds: Option<u32>,
    bytes_fetched: Option<u64>,
}

#[derive(Deserialize)]
struct EvalFixture {
    description: Option<String>,
    queries: Vec<EvalQuery>,
}

#[derive(Deserialize)]
struct EvalQuery {
    id: String,
    category: String,
    region: String,
    query: String,
    expected_lat: f64,
    expected_lon: f64,
    max_error_m: f64,
    #[serde(default)]
    expected_match_type: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct QueryOutcome {
    id: String,
    category: String,
    passed_top1: bool,
    passed_topk: bool,
    top1_error_m: Option<f64>,
    best_error_m: Option<f64>,
    top1_match_type: Option<String>,
    top1_label: Option<String>,
    latency_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CategoryStats {
    total: usize,
    passed_top1: usize,
    passed_topk: usize,
    lt_50m: usize,
    lt_250m: usize,
    lt_2500m: usize,
    no_result: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EvalBaseline {
    total: usize,
    top_k: usize,
    within_target_topk_pct: f64,
    within_target_top1_pct: f64,
    lt_50m_pct: f64,
    lt_250m_pct: f64,
    lt_2500m_pct: f64,
    mrr: f64,
    p50_ms: f64,
    p95_ms: f64,
    by_category: BTreeMap<String, CategoryStats>,
    outcomes: BTreeMap<String, QueryOutcome>,
}

pub fn run_eval(
    db_path: &Path,
    fixture_path: &Path,
    top_k: usize,
    save_baseline: Option<&Path>,
    baseline_path: Option<&Path>,
    max_drop_pct: f64,
    verbose: bool,
) -> Result<()> {
    let raw = std::fs::read_to_string(fixture_path)
        .with_context(|| format!("reading fixture {}", fixture_path.display()))?;
    let fixture: EvalFixture = serde_json::from_str(&raw)?;

    let txg_mode = is_txg_path(db_path);
    if let Some(desc) = &fixture.description {
        println!("Eval: {desc}");
    }
    println!(
        "Running {} queries (top_k={}, {}={})\n",
        fixture.queries.len(),
        top_k,
        if txg_mode { "txg" } else { "db" },
        db_path.display()
    );

    let run_results: Vec<EvalRunResult> = if txg_mode {
        let (base_dir, target) =
            if db_path.file_name().and_then(|s| s.to_str()) == Some("router.txg") {
                (
                    db_path.parent().unwrap_or(Path::new(".")).to_path_buf(),
                    TxgTarget::Routed {
                        router_path: "router.txg".to_string(),
                    },
                )
            } else if db_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("txg"))
            {
                let name = db_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("shard.txg")
                    .to_string();
                (
                    db_path.parent().unwrap_or(Path::new(".")).to_path_buf(),
                    TxgTarget::SingleShard { shard_path: name },
                )
            } else {
                (
                    db_path.to_path_buf(),
                    TxgTarget::Routed {
                        router_path: "router.txg".to_string(),
                    },
                )
            };
        let txg_opts = TxgQueryOptions {
            limit: top_k.max(5),
            ..TxgQueryOptions::default()
        };
        let src = FileRangeSource::new(&base_dir);
        fixture
            .queries
            .par_iter()
            .map_init(TxgCache::new, |cache, q| -> Result<EvalRunResult> {
                let t0 = Instant::now();
                let resp = run_sync(cache, &src, |c| step_search(&target, c, &q.query, &txg_opts))?;
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let hits = resp
                    .results
                    .into_iter()
                    .map(|r| EvalHit {
                        lat: r.lat,
                        lon: r.lon,
                        label: r.label,
                        match_type: r.match_level,
                    })
                    .collect();
                Ok(EvalRunResult {
                    results: hits,
                    total_ms: ms,
                    dfs_ms: ms,
                    rtt_rounds: Some(resp.range_stats.rtt_rounds),
                    bytes_fetched: Some(resp.range_stats.bytes_fetched),
                })
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        let engine = TexspaceEngine::open(db_path)?;
        let opts = QueryOptions {
            limit: top_k.max(5),
            ..QueryOptions::default()
        };
        let mut out = Vec::with_capacity(fixture.queries.len());
        for q in &fixture.queries {
            let resp = engine.query(&q.query, &opts)?;
            let hits = resp
                .results
                .into_iter()
                .map(|r| EvalHit {
                    lat: r.lat,
                    lon: r.lon,
                    label: r.label,
                    match_type: r.match_type,
                })
                .collect();
            out.push(EvalRunResult {
                results: hits,
                total_ms: resp.timings.total_ms,
                dfs_ms: resp.timings.texspace_dfs_ms,
                rtt_rounds: None,
                bytes_fetched: None,
            });
        }
        out
    };

    let mut lt_50m = 0usize;
    let mut lt_250m = 0usize;
    let mut lt_2500m = 0usize;
    let mut lt_10km = 0usize;
    let mut gt_10km = 0usize;
    let mut no_result = 0usize;
    let mut within_target = 0usize;
    let mut top1_within_target = 0usize;
    let mut mrr_sum = 0.0f64;

    let mut latencies_ms: Vec<f64> = Vec::with_capacity(fixture.queries.len());
    let mut dfs_ms: Vec<f64> = Vec::with_capacity(fixture.queries.len());
    let mut top1_errs_m: Vec<f64> = Vec::with_capacity(fixture.queries.len());
    let mut rtts_all: Vec<f64> = Vec::new();
    let mut bytes_all: Vec<f64> = Vec::new();
    let mut by_category: BTreeMap<String, CategoryStats> = BTreeMap::new();
    let mut outcomes: BTreeMap<String, QueryOutcome> = BTreeMap::new();

    for (q, resp) in fixture.queries.iter().zip(run_results.iter()) {
        latencies_ms.push(resp.total_ms);
        dfs_ms.push(resp.dfs_ms);
        if let Some(r) = resp.rtt_rounds {
            rtts_all.push(r as f64);
        }
        if let Some(b) = resp.bytes_fetched {
            bytes_all.push(b as f64);
        }

        let cat = by_category.entry(q.category.clone()).or_insert(CategoryStats {
            total: 0,
            passed_top1: 0,
            passed_topk: 0,
            lt_50m: 0,
            lt_250m: 0,
            lt_2500m: 0,
            no_result: 0,
        });
        cat.total += 1;

        if resp.results.is_empty() {
            no_result += 1;
            cat.no_result += 1;
            outcomes.insert(
                q.id.clone(),
                QueryOutcome {
                    id: q.id.clone(),
                    category: q.category.clone(),
                    passed_top1: false,
                    passed_topk: false,
                    top1_error_m: None,
                    best_error_m: None,
                    top1_match_type: None,
                    top1_label: None,
                    latency_ms: resp.total_ms,
                },
            );
            if verbose {
                println!(
                    "  [MISS] {:<28} ({:<18}) \"{}\" -> NO RESULT ({:.1}ms)",
                    q.id, q.category, q.query, resp.total_ms
                );
            }
            continue;
        }

        let top1_err = haversine_meters(
            q.expected_lat,
            q.expected_lon,
            resp.results[0].lat,
            resp.results[0].lon,
        );
        top1_errs_m.push(top1_err);
        let type_ok_top1 = q
            .expected_match_type
            .as_deref()
            .is_none_or(|mt| resp.results[0].match_type == mt);
        let passed_top1 = top1_err <= q.max_error_m && type_ok_top1;
        if passed_top1 {
            top1_within_target += 1;
            cat.passed_top1 += 1;
        }

        // MRR: reciprocal rank of first hit within max_error_m (across returned results).
        if let Some((rank_idx, _)) = resp.results.iter().enumerate().find(|(_, r)| {
            haversine_meters(q.expected_lat, q.expected_lon, r.lat, r.lon) <= q.max_error_m
                && q.expected_match_type
                    .as_deref()
                    .is_none_or(|mt| r.match_type == mt)
        }) {
            mrr_sum += 1.0 / ((rank_idx + 1) as f64);
        }

        // Paper Section 5.3: best distance among top-k results.
        let (best_rank, best_res, best_err) = resp
            .results
            .iter()
            .take(top_k)
            .enumerate()
            .map(|(i, r)| {
                let d = haversine_meters(q.expected_lat, q.expected_lon, r.lat, r.lon);
                (i + 1, r, d)
            })
            .min_by(|a, b| a.2.total_cmp(&b.2))
            .unwrap();

        let type_ok_topk = q
            .expected_match_type
            .as_deref()
            .is_none_or(|mt| best_res.match_type == mt);
        let passed_topk = best_err <= q.max_error_m && type_ok_topk;
        if passed_topk {
            within_target += 1;
            cat.passed_topk += 1;
        }

        if best_err < 50.0 {
            lt_50m += 1;
            cat.lt_50m += 1;
        }
        if best_err < 250.0 {
            lt_250m += 1;
            cat.lt_250m += 1;
        } else if best_err < 2_500.0 {
            lt_2500m += 1;
        } else if best_err < 10_000.0 {
            lt_10km += 1;
        } else {
            gt_10km += 1;
        }
        if best_err < 2_500.0 {
            cat.lt_2500m += 1;
        }

        outcomes.insert(
            q.id.clone(),
            QueryOutcome {
                id: q.id.clone(),
                category: q.category.clone(),
                passed_top1,
                passed_topk,
                top1_error_m: Some(top1_err),
                best_error_m: Some(best_err),
                top1_match_type: Some(resp.results[0].match_type.clone()),
                top1_label: Some(resp.results[0].label.clone()),
                latency_ms: resp.total_ms,
            },
        );

        if verbose || !passed_topk {
            let status = if passed_topk { "OK  " } else { "FAIL" };
            println!(
                "  [{status}] {:<28} [{}] \"{}\" -> #{} \"{}\" [{}] ({:.0}m, top1={:.0}m, {:.1}ms)",
                q.id,
                q.region,
                q.query,
                best_rank,
                best_res.label,
                best_res.match_type,
                best_err,
                top1_err,
                resp.total_ms
            );
        }
    }

    let n = fixture.queries.len().max(1) as f64;
    latencies_ms.sort_unstable_by(|a, b| a.total_cmp(b));
    dfs_ms.sort_unstable_by(|a, b| a.total_cmp(b));
    let p50 = percentile(&latencies_ms, 0.50);
    let p95 = percentile(&latencies_ms, 0.95);
    let p99 = percentile(&latencies_ms, 0.99);
    let dfs_p50 = percentile(&dfs_ms, 0.50);

    let within_topk_pct = 100.0 * within_target as f64 / n;
    let within_top1_pct = 100.0 * top1_within_target as f64 / n;
    let lt_50m_pct = 100.0 * lt_50m as f64 / n;
    let lt_250m_pct = 100.0 * lt_250m as f64 / n;
    let lt_2500m_pct = 100.0 * (lt_250m + lt_2500m) as f64 / n;
    let lt_10km_pct = 100.0 * (lt_250m + lt_2500m + lt_10km) as f64 / n;
    let mrr = mrr_sum / n;

    println!("\n=== Eval Summary ({} queries) ===", fixture.queries.len());
    println!(
        "  Target pass (top-{top_k}): {within_target}/{} ({within_topk_pct:.1}%) | top-1: {top1_within_target}/{} ({within_top1_pct:.1}%) | MRR={mrr:.3}",
        fixture.queries.len(),
        fixture.queries.len()
    );
    println!(
        "  Distance (top-{top_k}): <50m={lt_50m} ({lt_50m_pct:.1}%) | <250m={lt_250m} ({lt_250m_pct:.1}%) | <2.5km={} ({lt_2500m_pct:.1}%) | <10km={} ({lt_10km_pct:.1}%) | >10km={gt_10km} | miss={no_result}",
        lt_250m + lt_2500m,
        lt_250m + lt_2500m + lt_10km,
    );
    top1_errs_m.sort_unstable_by(|a, b| a.total_cmp(b));
    let err_p50 = percentile(&top1_errs_m, 0.50);
    let err_p75 = percentile(&top1_errs_m, 0.75);
    let err_p90 = percentile(&top1_errs_m, 0.90);
    let err_p95 = percentile(&top1_errs_m, 0.95);
    println!(
        "  Top-1 Error Quantiles: p50={err_p50:.1}m  p75={err_p75:.1}m  p90={err_p90:.1}m  p95={err_p95:.1}m"
    );
    if !rtts_all.is_empty() {
        rtts_all.sort_unstable_by(|a, b| a.total_cmp(b));
        bytes_all.sort_unstable_by(|a, b| a.total_cmp(b));
        println!(
            "  TXG I/O (per-thread warm cache): RTTs p50={:.0} p95={:.0} | bytes p50={:.1} KB p95={:.1} KB",
            percentile(&rtts_all, 0.50),
            percentile(&rtts_all, 0.95),
            percentile(&bytes_all, 0.50) / 1024.0,
            percentile(&bytes_all, 0.95) / 1024.0,
        );
    }
    println!(
        "  Latency: p50={p50:.2}ms  p95={p95:.2}ms  p99={p99:.2}ms | TEXSPACE DFS p50={dfs_p50:.2}ms"
    );

    println!("\n=== Breakdown by Category ===");
    println!(
        "  {:<24} {:>5} {:>8} {:>8} {:>8} {:>8}",
        "category", "count", "top-1", "top-k", "<50m", "<250m"
    );
    for (cat_name, st) in &by_category {
        let cn = st.total.max(1) as f64;
        println!(
            "  {:<24} {:>5} {:>7.1}% {:>7.1}% {:>7.1}% {:>7.1}%",
            cat_name,
            st.total,
            100.0 * st.passed_top1 as f64 / cn,
            100.0 * st.passed_topk as f64 / cn,
            100.0 * st.lt_50m as f64 / cn,
            100.0 * st.lt_250m as f64 / cn,
        );
    }

    let current = EvalBaseline {
        total: fixture.queries.len(),
        top_k,
        within_target_topk_pct: within_topk_pct,
        within_target_top1_pct: within_top1_pct,
        lt_50m_pct,
        lt_250m_pct,
        lt_2500m_pct,
        mrr,
        p50_ms: p50,
        p95_ms: p95,
        by_category,
        outcomes,
    };

    if let Some(save_path) = save_baseline {
        if let Some(parent) = save_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(save_path, serde_json::to_string_pretty(&current)?)?;
        println!("\nSaved baseline to {}", save_path.display());
    }

    if let Some(base_path) = baseline_path {
        let base: EvalBaseline = serde_json::from_str(&std::fs::read_to_string(base_path)?)?;
        println!("\n=== Regression Diff vs {} ===", base_path.display());
        let mut regressed = Vec::new();
        let mut improved = Vec::new();
        for (id, cur) in &current.outcomes {
            if let Some(prev) = base.outcomes.get(id) {
                if prev.passed_topk && !cur.passed_topk {
                    regressed.push((id, prev, cur));
                } else if !prev.passed_topk && cur.passed_topk {
                    improved.push((id, prev, cur));
                }
            }
        }
        println!(
            "  top-k: {:.1}% -> {:.1}% ({:+.1}pp) | top-1: {:.1}% -> {:.1}% ({:+.1}pp) | MRR: {:.3} -> {:.3}",
            base.within_target_topk_pct,
            current.within_target_topk_pct,
            current.within_target_topk_pct - base.within_target_topk_pct,
            base.within_target_top1_pct,
            current.within_target_top1_pct,
            current.within_target_top1_pct - base.within_target_top1_pct,
            base.mrr,
            current.mrr
        );
        for (id, _, cur) in &improved {
            println!("  [IMPROVED ] {id} -> {:?}", cur.top1_label);
        }
        for (id, prev, cur) in &regressed {
            println!(
                "  [REGRESSED] {id}: prev={:?} ({:?}m) -> now={:?} ({:?}m)",
                prev.top1_label, prev.best_error_m, cur.top1_label, cur.best_error_m
            );
        }

        let topk_drop = base.within_target_topk_pct - current.within_target_topk_pct;
        let top1_drop = base.within_target_top1_pct - current.within_target_top1_pct;
        if topk_drop > max_drop_pct || top1_drop > max_drop_pct {
            bail!(
                "REGRESSION GATE FAILED: top-k dropped {:.2}pp / top-1 dropped {:.2}pp (limit {:.2}pp, {} newly broken queries)",
                topk_drop,
                top1_drop,
                max_drop_pct,
                regressed.len()
            );
        }
        println!("  [GATE PASS] Within allowed regression threshold ({max_drop_pct:.1}pp)");
    }

    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}
