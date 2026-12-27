//! Parallel CSV/NDJSON batch geocoding over SQLite shards or cloud-native `.txg` archives.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use texspace_engine::{to_compact_search_json, QueryOptions, RankingProfile, TexspaceEngine};

use crate::eval;

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_batch(
    db: PathBuf,
    overlays: Vec<PathBuf>,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    query_col: Option<String>,
    threads: usize,
    limit: usize,
    profile: RankingProfile,
    compact: bool,
    dump_features: bool,
    stats: bool,
) -> Result<()> {
    if eval::is_txg_path(&db) {
        return run_batch_txg(BatchTxgConfig {
            db,
            input,
            output,
            query_col,
            threads,
            limit,
            dump_features,
            stats,
        });
    }
    let t0 = Instant::now();
    let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
    let opts = QueryOptions {
        limit,
        profile,
        include_features: dump_features,
        ..QueryOptions::default()
    };

    let pool = if threads != 1 {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if threads > 0 {
            builder = builder.num_threads(threads);
        }
        Some(builder.build()?)
    } else {
        None
    };

    let is_csv = input.as_ref().is_some_and(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
    });

    if is_csv {
        let in_path = input.unwrap();
        let mut rdr = csv::Reader::from_path(&in_path)
            .with_context(|| format!("opening batch CSV {}", in_path.display()))?;
        let headers = rdr.headers()?.clone();
        let q_col_idx = match query_col {
            Some(ref cname) => headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(cname))
                .with_context(|| format!("column '{cname}' not found in {}", in_path.display()))?,
            None => headers
                .iter()
                .position(|h| {
                    matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "query" | "address" | "full_address" | "text" | "location"
                    )
                })
                .unwrap_or(0),
        };
        let rows: Vec<csv::StringRecord> = rdr.records().collect::<std::result::Result<_, _>>()?;
        let n = rows.len();

        let geocode_row = |rec: &csv::StringRecord| -> Vec<String> {
            let q = rec.get(q_col_idx).unwrap_or("");
            let mut out_row: Vec<String> = rec.iter().map(String::from).collect();
            match engine.query(q, &opts) {
                Ok(resp) => {
                    if let Some(top) = resp.results.first() {
                        out_row.push(format!("{:.6}", top.lat));
                        out_row.push(format!("{:.6}", top.lon));
                        out_row.push(top.label.clone());
                        out_row.push(top.layer.as_str().to_string());
                        out_row.push(top.match_level.clone());
                        out_row.push(format!("{:.3}", top.confidence));
                        out_row.push(top.apn.clone().unwrap_or_default());
                    } else {
                        out_row.extend(std::iter::repeat_n(String::new(), 7));
                    }
                }
                Err(_) => {
                    out_row.extend(std::iter::repeat_n(String::new(), 7));
                }
            }
            out_row
        };

        let out_rows: Vec<Vec<String>> = match &pool {
            Some(tp) => tp.install(|| rows.par_iter().map(geocode_row).collect()),
            None => rows.iter().map(geocode_row).collect(),
        };

        let mut writer: Box<dyn Write> = match output {
            Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
            None => Box::new(BufWriter::new(io::stdout().lock())),
        };
        let mut wtr = csv::Writer::from_writer(&mut writer);
        let mut out_headers: Vec<String> = headers.iter().map(String::from).collect();
        out_headers.extend([
            "texspace_lat".to_string(),
            "texspace_lon".to_string(),
            "texspace_label".to_string(),
            "texspace_layer".to_string(),
            "texspace_match_level".to_string(),
            "texspace_confidence".to_string(),
            "texspace_apn".to_string(),
        ]);
        wtr.write_record(&out_headers)?;
        for r in out_rows {
            wtr.write_record(&r)?;
        }
        wtr.flush()?;
        drop(wtr);
        writer.flush()?;

        if stats {
            let secs = t0.elapsed().as_secs_f64().max(1e-6);
            let qps = n as f64 / secs;
            eprintln!(
                "[batch CSV] geocoded {n} rows in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
                qps * 60.0
            );
        }
        return Ok(());
    }

    // NDJSON mode (stdin or --input file), preserving input ordering across parallel chunks!
    let mut lines_in: Vec<(String, String)> = Vec::new();
    let reader: Box<dyn BufRead> = match input {
        Some(ref p) => Box::new(BufReader::new(
            File::open(p).with_context(|| format!("opening batch input {}", p.display()))?,
        )),
        None => Box::new(BufReader::new(io::stdin().lock())),
    };
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = serde_json::from_str(trimmed)?;
        let id = req
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let query = req
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        lines_in.push((id, query));
    }

    let n = lines_in.len();
    let eval_item = |(id, query): &(String, String)| -> Result<serde_json::Value> {
        let resp = engine.query(query, &opts)?;
        if compact {
            let mut val = to_compact_search_json(&resp);
            if !id.is_empty() {
                val["id"] = serde_json::json!(id);
            }
            Ok(val)
        } else {
            Ok(serde_json::json!({
                "id": id,
                "query": query,
                "total_ms": resp.timings.total_ms,
                "dfs_ms": resp.timings.texspace_dfs_ms,
                "results": resp.results,
            }))
        }
    };

    let out_vals: Vec<Result<serde_json::Value>> = match &pool {
        Some(tp) => tp.install(|| lines_in.par_iter().map(eval_item).collect()),
        None => lines_in.iter().map(eval_item).collect(),
    };

    let mut out_w: Box<dyn Write> = match output {
        Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };
    for item in out_vals {
        let v = item?;
        serde_json::to_writer(&mut out_w, &v)?;
        writeln!(out_w)?;
    }
    out_w.flush()?;

    if stats {
        let secs = t0.elapsed().as_secs_f64().max(1e-6);
        let qps = n as f64 / secs;
        eprintln!(
            "[batch NDJSON] geocoded {n} queries in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
            qps * 60.0
        );
    }
    Ok(())
}

struct BatchTxgConfig {
    db: PathBuf,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    query_col: Option<String>,
    threads: usize,
    limit: usize,
    dump_features: bool,
    stats: bool,
}

fn run_batch_txg(cfg: BatchTxgConfig) -> Result<()> {
    let BatchTxgConfig {
        db,
        input,
        output,
        query_col,
        threads,
        limit,
        dump_features,
        stats,
    } = cfg;
    use texspace_txg::{TxgCache, TxgLocalEngine, TxgQueryOptions, set_dump_rank_features};

    set_dump_rank_features(dump_features);
    let t0 = Instant::now();
    let engine = TxgLocalEngine::open(&db)?;
    let _ = engine.warm_router();
    let txg_opts = TxgQueryOptions {
        limit,
        ..TxgQueryOptions::default()
    };

    let pool = if threads != 1 {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if threads > 0 {
            builder = builder.num_threads(threads);
        }
        Some(builder.build()?)
    } else {
        None
    };

    let is_csv = input.as_ref().is_some_and(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
    });

    if is_csv {
        let in_path = input.unwrap();
        let mut rdr = csv::Reader::from_path(&in_path)
            .with_context(|| format!("opening batch CSV {}", in_path.display()))?;
        let headers = rdr.headers()?.clone();
        let q_col_idx = match query_col {
            Some(ref cname) => headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(cname))
                .with_context(|| format!("column '{cname}' not found in {}", in_path.display()))?,
            None => headers
                .iter()
                .position(|h| {
                    matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "query" | "address" | "full_address" | "text" | "location"
                    )
                })
                .unwrap_or(0),
        };
        let rows: Vec<csv::StringRecord> =
            rdr.records().collect::<std::result::Result<_, _>>()?;
        let n = rows.len();

        let geocode_one = |cache: &mut TxgCache, rec: &csv::StringRecord| -> Vec<String> {
            let q = rec.get(q_col_idx).unwrap_or("");
            let mut out_row: Vec<String> = rec.iter().map(String::from).collect();
            match engine.search_with_cache(cache, q, &txg_opts) {
                Ok(resp) => {
                    if let Some(top) = resp.results.first() {
                        out_row.push(format!("{:.6}", top.lat));
                        out_row.push(format!("{:.6}", top.lon));
                        out_row.push(top.label.clone());
                        out_row.push(top.layer.clone());
                        out_row.push(top.match_level.clone());
                        out_row.push(format!("{:.3}", top.confidence));
                        out_row.push(top.apn.clone().unwrap_or_default());
                    } else {
                        out_row.extend(std::iter::repeat_n(String::new(), 7));
                    }
                }
                Err(_) => {
                    out_row.extend(std::iter::repeat_n(String::new(), 7));
                }
            }
            out_row
        };

        let cache_pool: std::sync::Mutex<Vec<TxgCache>> = std::sync::Mutex::new(Vec::new());
        let checkout_cache = || -> TxgCache {
            cache_pool
                .lock()
                .ok()
                .and_then(|mut g| g.pop())
                .unwrap_or_else(|| engine.make_cache())
        };
        let checkin_cache = |c: TxgCache| {
            if let Ok(mut g) = cache_pool.lock() {
                g.push(c);
            }
        };
        let out_rows: Vec<Vec<String>> = match &pool {
            Some(tp) => tp.install(|| {
                rows.par_chunks(8)
                    .flat_map_iter(|chunk| {
                        let mut c = checkout_cache();
                        let v: Vec<_> = chunk.iter().map(|rec| geocode_one(&mut c, rec)).collect();
                        checkin_cache(c);
                        v
                    })
                    .collect()
            }),
            None => {
                let mut c = engine.make_cache();
                rows.iter().map(|rec| geocode_one(&mut c, rec)).collect()
            }
        };

        let mut writer: Box<dyn Write> = match output {
            Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
            None => Box::new(BufWriter::new(io::stdout().lock())),
        };
        let mut wtr = csv::Writer::from_writer(&mut writer);
        let mut out_headers: Vec<String> = headers.iter().map(String::from).collect();
        out_headers.extend([
            "texspace_lat".to_string(),
            "texspace_lon".to_string(),
            "texspace_label".to_string(),
            "texspace_layer".to_string(),
            "texspace_match_level".to_string(),
            "texspace_confidence".to_string(),
            "texspace_apn".to_string(),
        ]);
        wtr.write_record(&out_headers)?;
        for r in out_rows {
            wtr.write_record(&r)?;
        }
        wtr.flush()?;
        drop(wtr);
        writer.flush()?;

        if stats {
            let secs = t0.elapsed().as_secs_f64().max(1e-6);
            let qps = n as f64 / secs;
            eprintln!(
                "[batch TXG mmap CSV] geocoded {n} rows in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
                qps * 60.0
            );
        }
        std::mem::forget((pool, cache_pool, engine));
        return Ok(());
    }

    // NDJSON mode
    let mut lines_in: Vec<(String, String)> = Vec::new();
    let reader: Box<dyn BufRead> = match input {
        Some(ref p) => Box::new(BufReader::new(
            File::open(p).with_context(|| format!("opening batch input {}", p.display()))?,
        )),
        None => Box::new(BufReader::new(io::stdin().lock())),
    };
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = serde_json::from_str(trimmed)?;
        let id = req
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let query = req
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        lines_in.push((id, query));
    }

    let n = lines_in.len();
    let eval_one = |cache: &mut TxgCache, (id, query): &(String, String)| -> Result<serde_json::Value> {
        let qt0 = Instant::now();
        let resp = engine.search_with_cache(cache, query, &txg_opts)?;
        let ms = qt0.elapsed().as_secs_f64() * 1000.0;
        let mut val = serde_json::json!({
            "query": query,
            "ms": (ms * 100.0).round() / 100.0,
            "results": resp.results,
            "range_stats": resp.range_stats,
        });
        if !id.is_empty() {
            val["id"] = serde_json::json!(id);
        }
        Ok(val)
    };

    let cache_pool: std::sync::Mutex<Vec<TxgCache>> = std::sync::Mutex::new(Vec::new());
    let checkout_cache = || -> TxgCache {
        cache_pool
            .lock()
            .ok()
            .and_then(|mut g| g.pop())
            .unwrap_or_else(|| engine.make_cache())
    };
    let checkin_cache = |c: TxgCache| {
        if let Ok(mut g) = cache_pool.lock() {
            g.push(c);
        }
    };
    let out_vals: Vec<Result<serde_json::Value>> = match &pool {
        Some(tp) => tp.install(|| {
            lines_in
                .par_chunks(8)
                .flat_map_iter(|chunk| {
                    let mut c = checkout_cache();
                    let v: Vec<_> = chunk.iter().map(|item| eval_one(&mut c, item)).collect();
                    checkin_cache(c);
                    v
                })
                .collect()
        }),
        None => {
            let mut c = engine.make_cache();
            lines_in.iter().map(|item| eval_one(&mut c, item)).collect()
        }
    };

    let mut out_w: Box<dyn Write> = match output {
        Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };
    for item in out_vals {
        let v = item?;
        serde_json::to_writer(&mut out_w, &v)?;
        writeln!(out_w)?;
    }
    out_w.flush()?;

    if stats {
        let secs = t0.elapsed().as_secs_f64().max(1e-6);
        let qps = n as f64 / secs;
        eprintln!(
            "[batch TXG mmap NDJSON] geocoded {n} queries in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
            qps * 60.0
        );
    }
    std::mem::forget((pool, cache_pool, engine));
    Ok(())
}

