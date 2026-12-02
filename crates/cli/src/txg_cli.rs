//! CLI helpers for packing and querying TXG v2 HTTP-Range archives (`router.txg` + `shards/*.txg`).

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use rayon::prelude::*;
use texspace_index::pack_directory_to_txg;
use texspace_txg::{
    FileRangeSource, RangeReq, RangeSource, TxgCache, TxgEnrichSpec, TxgNearbyRequest,
    TxgQueryOptions, TxgTarget, run_sync, step_autocomplete, step_enrich, step_layer_lookup,
    step_nearby, step_reverse, step_search, step_timezone, step_verify,
};

/// Parallel HTTP `206 Partial Content` Range transport backed by `curl`.
pub struct HttpRangeSource {
    base_url: String,
}

impl HttpRangeSource {
    pub fn new(base_url: impl Into<String>) -> Self {
        let mut url = base_url.into();
        while url.ends_with('/') {
            url.pop();
        }
        Self { base_url: url }
    }
}

impl RangeSource for HttpRangeSource {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>> {
        reqs.par_iter()
            .map(|req| {
                let url = if req.path.starts_with("http://") || req.path.starts_with("https://") {
                    req.path.clone()
                } else if self.base_url.ends_with(".txg") {
                    self.base_url.clone()
                } else {
                    format!("{}/{}", self.base_url, req.path)
                };
                let end = req.offset + req.len.saturating_sub(1) as u64;
                let range = format!("{}-{end}", req.offset);
                let out = Command::new("curl")
                    .args([
                        "-fsSL",
                        "--retry",
                        "1",
                        "-r",
                        &range,
                        "-H",
                        "User-Agent: texspace-txg/0.6",
                        &url,
                    ])
                    .output()
                    .map_err(|e| anyhow!("failed to invoke curl for {url}: {e}"))?;
                if !out.status.success() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    bail!("HTTP Range {range} failed for {url}: {}", err.trim());
                }
                if !req.clamp_eof && out.stdout.len() < req.len as usize {
                    bail!(
                        "HTTP Range {range} for {url} returned short body ({} < {} bytes)",
                        out.stdout.len(),
                        req.len
                    );
                }
                Ok(out.stdout)
            })
            .collect()
    }
}

pub fn run_pack_txg(
    from: &Path,
    out: &Path,
    shards: Option<&str>,
    jobs: usize,
) -> Result<()> {
    let filter: Option<Vec<String>> = shards.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    });
    let report = pack_directory_to_txg(from, out, filter.as_deref(), jobs)?;
    println!(
        "Packed {} TXG shard(s) + router.txg into {} in {:.2}s ({:.2} MB total)",
        report.shards.len(),
        out.display(),
        report.elapsed_secs,
        report.total_bytes as f64 / 1e6,
    );
    if let Some(ref r) = report.router {
        println!(
            "  router.txg : {:7.2} MB | root={:.1} KB ({:.1} KB raw) | attrs={} ({} blks) | admins={} ({} blks)",
            r.file_bytes as f64 / 1e6,
            r.root_comp_bytes as f64 / 1024.0,
            r.root_raw_bytes as f64 / 1024.0,
            r.total_attrs,
            r.attr_blocks,
            r.total_admins,
            r.admin_blocks,
        );
    }
    for s in &report.shards {
        println!(
            "  {:12}: {:7.2} MB | root={:5.1} KB | macro={:4.1} KB | ents={:9} | addrs={:10} | attrs={:8} | {:.2}s",
            s.shard_id,
            s.stats.file_bytes as f64 / 1e6,
            s.stats.root_comp_bytes as f64 / 1024.0,
            s.stats.macro_admin_comp_bytes as f64 / 1024.0,
            s.stats.entity_count,
            s.stats.address_count,
            s.stats.attr_count,
            s.elapsed_secs,
        );
    }
    Ok(())
}

fn split_csv_args(vals: &[String]) -> Vec<String> {
    vals.iter()
        .flat_map(|v| v.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn run_txg_query(
    source_spec: &str,
    mode: &str,
    query: Option<&str>,
    lat: Option<f64>,
    lon: Option<f64>,
    focus_lat: Option<f64>,
    focus_lon: Option<f64>,
    radius_m: f64,
    category: Option<&str>,
    layers: &[String],
    overlays: &[String],
    spatial: bool,
    include_geometry: bool,
    no_reverse: bool,
    no_timezone: bool,
    limit: usize,
    json_out: bool,
) -> Result<()> {
    let is_http = source_spec.starts_with("http://") || source_spec.starts_with("https://");
    let target = if source_spec.ends_with("router.txg") {
        TxgTarget::Routed {
            router_path: "router.txg".to_string(),
        }
    } else if source_spec.ends_with(".txg") {
        let name = Path::new(source_spec)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("shard.txg")
            .to_string();
        TxgTarget::SingleShard { shard_path: name }
    } else {
        TxgTarget::Routed {
            router_path: "router.txg".to_string(),
        }
    };

    let opts = TxgQueryOptions {
        limit,
        focus_lat,
        focus_lon,
    };

    let mut cache = TxgCache::new();
    for ov in split_csv_args(overlays) {
        cache.add_overlay_path(ov);
    }
    let layer_list = split_csv_args(layers);
    let t0 = Instant::now();

    let execute = |src: &dyn RangeSource, cache: &mut TxgCache| -> Result<serde_json::Value> {
        let wrapper = DynSource(src);
        match mode {
            "search" => {
                let q = query.ok_or_else(|| anyhow!("query text required for search mode"))?;
                let resp = run_sync(cache, &wrapper, |c| step_search(&target, c, q, &opts))?;
                Ok(serde_json::to_value(resp)?)
            }
            "verify" => {
                let q = query.ok_or_else(|| anyhow!("query text required for verify mode"))?;
                let resp = run_sync(cache, &wrapper, |c| step_verify(&target, c, q, &opts))?;
                Ok(serde_json::to_value(resp)?)
            }
            "autocomplete" => {
                let q = query.ok_or_else(|| anyhow!("prefix text required for autocomplete mode"))?;
                let resp = run_sync(cache, &wrapper, |c| step_autocomplete(&target, c, q, &opts))?;
                Ok(serde_json::to_value(resp)?)
            }
            "reverse" => {
                let la = lat.ok_or_else(|| anyhow!("--lat required for reverse mode"))?;
                let lo = lon.ok_or_else(|| anyhow!("--lon required for reverse mode"))?;
                let resp = run_sync(cache, &wrapper, |c| step_reverse(&target, c, la, lo, limit))?;
                Ok(serde_json::to_value(resp)?)
            }
            "timezone" => {
                let la = lat.ok_or_else(|| anyhow!("--lat required for timezone mode"))?;
                let lo = lon.ok_or_else(|| anyhow!("--lon required for timezone mode"))?;
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let tz_rel = if source_spec.ends_with(".txg") {
                    Path::new(source_spec)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("tz.txg")
                } else {
                    "tz.txg"
                };
                let resp = run_sync(cache, &wrapper, |c| step_timezone(tz_rel, c, la, lo, ts))?;
                Ok(serde_json::to_value(resp)?)
            }
            "layer" => {
                let la = lat.ok_or_else(|| anyhow!("--lat required for layer mode"))?;
                let lo = lon.ok_or_else(|| anyhow!("--lon required for layer mode"))?;
                let layer_rel = if let Some(first) = layer_list.first() {
                    first.as_str()
                } else if source_spec.ends_with(".txg") {
                    Path::new(source_spec)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("layer.txg")
                } else {
                    bail!("specify a .txg file via --txg or --layers for layer mode");
                };
                let resp = run_sync(cache, &wrapper, |c| {
                    step_layer_lookup(layer_rel, c, la, lo, include_geometry, limit)
                })?;
                Ok(serde_json::to_value(resp)?)
            }
            "enrich" => {
                let la = lat.ok_or_else(|| anyhow!("--lat required for enrich mode"))?;
                let lo = lon.ok_or_else(|| anyhow!("--lon required for enrich mode"))?;
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let spec = TxgEnrichSpec {
                    reverse: !no_reverse,
                    timezone: !no_timezone,
                    spatial,
                    tz_path: None,
                    timestamp: Some(ts),
                    layers: layer_list.clone(),
                    include_geometry,
                };
                let resp = run_sync(cache, &wrapper, |c| step_enrich(&target, c, la, lo, &spec))?;
                Ok(serde_json::to_value(resp)?)
            }
            "nearby" => {
                let req = TxgNearbyRequest {
                    query: query.map(|s| s.to_string()),
                    category: category.map(|s| s.to_string()),
                    lat,
                    lon,
                    radius_m,
                    limit,
                    include_planet: true,
                    include_overlays: true,
                    focus_lat,
                    focus_lon,
                };
                let resp = run_sync(cache, &wrapper, |c| step_nearby(&target, c, &req))?;
                Ok(serde_json::to_value(resp)?)
            }
            other => bail!(
                "unknown txg mode '{other}' (expected search|verify|autocomplete|reverse|timezone|layer|enrich|nearby)"
            ),
        }
    };

    let val = if is_http {
        let base = source_spec
            .strip_suffix("/router.txg")
            .unwrap_or(source_spec);
        let http = HttpRangeSource::new(base);
        execute(&http, &mut cache)?
    } else {
        let p = Path::new(source_spec);
        let base = if p.file_name().and_then(|s| s.to_str()) == Some("router.txg") {
            p.parent().unwrap_or(Path::new("."))
        } else {
            p
        };
        let fs = FileRangeSource::new(base);
        execute(&fs, &mut cache)?
    };
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else {
        let rs = &val["range_stats"];
        println!(
            "TXG {mode} ({elapsed_ms:.2} ms | rtts={} ranges={} cache_hits={} bytes={:.1} KB)",
            rs["rtt_rounds"],
            rs["range_requests"],
            rs["cache_hits"],
            rs["bytes_fetched"].as_u64().unwrap_or(0) as f64 / 1024.0,
        );
        if mode == "verify" {
            println!(
                "  status={} verified={} deliverable={} conf={} label={:?} apn={:?}",
                val["status"],
                val["verified"],
                val["deliverable"],
                val["confidence"],
                val["label"],
                val["apn"],
            );
            println!("  lines={}", val["formatted_lines"]);
            println!("  corrections={}", val["corrections"]);
        } else if mode == "layer" {
            if let Some(arr) = val["matches"].as_array() {
                for (i, m) in arr.iter().enumerate() {
                    println!(
                        "  {}. [{}] id={} props={}",
                        i + 1,
                        val["layer"].as_str().unwrap_or(""),
                        m["id"].as_str().unwrap_or(""),
                        m["properties"],
                    );
                }
            }
        } else if mode == "enrich" {
            if let Some(rev) = val.get("reverse").filter(|v| !v.is_null()) {
                println!("  reverse : {}", rev["label"].as_str().unwrap_or(""));
            }
            if let Some(tz) = val.get("timezone").filter(|v| !v.is_null()) {
                println!(
                    "  timezone: {} ({}, {})",
                    tz["tzid"].as_str().unwrap_or(""),
                    tz["abbreviation"].as_str().unwrap_or(""),
                    tz["utc_offset"].as_str().unwrap_or("")
                );
            }
            if let Some(layers_obj) = val.get("layers").and_then(|v| v.as_object()) {
                for (k, v) in layers_obj {
                    println!("  layer[{k}]: {}", v);
                }
            }
        } else if mode == "nearby" {
            if let Some(al) = val["anchor_label"].as_str() {
                println!(
                    "  anchor: {} ({:.5}, {:.5}) radius={:.0}m",
                    al,
                    val["anchor_lat"].as_f64().unwrap_or(0.0),
                    val["anchor_lon"].as_f64().unwrap_or(0.0),
                    val["radius_m"].as_f64().unwrap_or(0.0),
                );
            }
            if let Some(arr) = val["results"].as_array() {
                for (i, r) in arr.iter().enumerate() {
                    println!(
                        "  {}. {} [{} | {}] {:.0}m @ {:.0}° ({:.5}, {:.5})",
                        i + 1,
                        r["label"].as_str().unwrap_or(""),
                        r["layer"].as_str().unwrap_or(""),
                        r["shard_id"].as_str().unwrap_or(""),
                        r["distance_m"].as_f64().unwrap_or(0.0),
                        r["bearing_deg"].as_f64().unwrap_or(0.0),
                        r["lat"].as_f64().unwrap_or(0.0),
                        r["lon"].as_f64().unwrap_or(0.0),
                    );
                }
            }
        } else if let Some(arr) = val["results"].as_array() {
            for (i, r) in arr.iter().enumerate() {
                println!(
                    "  {}. {} [{}/{}] ({:.5}, {:.5}) conf={} apn={:?}",
                    i + 1,
                    r["label"].as_str().unwrap_or(""),
                    r["layer"].as_str().unwrap_or(""),
                    r["match_level"].as_str().unwrap_or(""),
                    r["lat"].as_f64().unwrap_or(0.0),
                    r["lon"].as_f64().unwrap_or(0.0),
                    r["confidence"],
                    r["apn"].as_str(),
                );
            }
        }
    }
    Ok(())
}

struct DynSource<'a>(&'a dyn RangeSource);

impl RangeSource for DynSource<'_> {
    fn read_ranges(&self, reqs: &[RangeReq]) -> Result<Vec<Vec<u8>>> {
        self.0.read_ranges(reqs)
    }
}
