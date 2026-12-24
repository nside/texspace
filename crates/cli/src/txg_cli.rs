//! CLI helpers for packing and querying TXG v4 HTTP-Range archives (`router.txg` + `shards/*.txg`).

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use rayon::prelude::*;
use texspace_index::{TxgPackOptions, pack_directory_to_txg_with_opts, repack_router_txg};
use texspace_txg::{
    Compression, MmapRangeSource, RangeReq, RangeSource, TxgCache, TxgEnrichSpec, TxgNearbyRequest,
    TxgQueryOptions, TxgTarget, repack_router_codec, repack_shard_codec, run_sync, search_sync,
    step_autocomplete, step_enrich, step_layer_lookup, step_nearby, step_reverse, step_timezone,
    step_verify,
};

/// Parallel HTTP `206 Partial Content` Range transport backed by `curl`.
pub struct HttpRangeSource {
    base_url: String,
}

const PUBLIC_V4: &str = "https://shards.texspace.dev/txg/v4";

fn release_url(base: &str, manifest: &serde_json::Value) -> Result<String> {
    let Some(release) = manifest.get("release") else {
        // Older manifests describe the files directly at the stable prefix.
        return Ok(base.to_owned());
    };
    let digest = release.as_str().unwrap_or_default();
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    {
        bail!("Invalid TXG manifest release");
    }
    let suffix = &base[PUBLIC_V4.len()..];
    Ok(format!("{PUBLIC_V4}/releases/{digest}{suffix}"))
}

impl HttpRangeSource {
    pub fn new(base_url: &str) -> Result<Self> {
        let base = base_url.trim_end_matches('/');
        let shard = base
            .strip_prefix(PUBLIC_V4)
            .is_some_and(|p| p.starts_with("/shards/") && p.ends_with(".txg") && !p.contains('?'));
        if base != PUBLIC_V4 && !shard {
            return Ok(Self {
                base_url: base.to_owned(),
            });
        }
        // Resolve once per query, before the router and shard reads run in parallel.
        let out = Command::new("curl")
            .args(["-sSL", "--retry", "1", "-w", "\n%{http_code}"])
            .arg(format!("{PUBLIC_V4}/manifest.json"))
            .output()?;
        if !out.status.success() {
            bail!(
                "TXG manifest request failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let (body, status) = std::str::from_utf8(&out.stdout)?
            .rsplit_once('\n')
            .ok_or_else(|| anyhow!("Missing TXG manifest status"))?;
        let base_url = match status {
            "404" => base.to_owned(),
            "200" => release_url(base, &serde_json::from_str(body)?)?,
            _ => bail!("TXG manifest request failed: HTTP {status}"),
        };
        Ok(Self { base_url })
    }
}

#[test]
fn public_archive_paths_pin_the_same_release() {
    let digest = "ac".repeat(32);
    let shard = format!("{PUBLIC_V4}/shards/example.txg");
    let manifest = serde_json::json!({"release": digest});
    let root = release_url(PUBLIC_V4, &manifest).unwrap();
    assert_eq!(root, format!("{PUBLIC_V4}/releases/{digest}"));
    assert_eq!(
        release_url(&shard, &manifest).unwrap(),
        format!("{root}/shards/example.txg")
    );
    assert_eq!(release_url(&shard, &serde_json::json!({})).unwrap(), shard);
    assert!(release_url(&shard, &serde_json::json!({"release": "../bad"})).is_err());
    assert_eq!(HttpRangeSource::new(&root).unwrap().base_url, root);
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

fn parse_txg_codec(s: &str) -> Result<Compression> {
    match s.trim().to_ascii_lowercase().as_str() {
        "deflate" | "zlib" => Ok(Compression::Deflate),
        "lz4" => Ok(Compression::Lz4),
        "none" | "raw" => Ok(Compression::None),
        other => bail!("unsupported TXG codec '{other}' (expected deflate|lz4|none)"),
    }
}

fn parse_txg_format(s: &str) -> Result<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "v4" | "4" => Ok(4),
        other => bail!("unsupported TXG format '{other}' (expected v4)"),
    }
}

pub fn run_pack_txg(
    from: &Path,
    out: &Path,
    shards: Option<&str>,
    router_only: bool,
    format: &str,
    codec: &str,
    jobs: usize,
) -> Result<()> {
    let format_version = parse_txg_format(format)?;
    let compression = parse_txg_codec(codec)?;
    let filter: Option<Vec<String>> = shards.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    });
    if router_only {
        let t0 = Instant::now();
        let r = repack_router_txg(from, out, filter.as_deref(), jobs)?;
        println!(
            "Repacked router.txg into {} in {:.2}s ({:.2} MB | root={:.1} KB | attrs={} ({} blks) | admins={} ({} blks) | hot={} blks | trigrams={} blks)",
            out.display(),
            t0.elapsed().as_secs_f64(),
            r.file_bytes as f64 / 1e6,
            r.root_comp_bytes as f64 / 1024.0,
            r.total_attrs,
            r.attr_blocks,
            r.total_admins,
            r.admin_blocks,
            r.hot_place_blocks,
            r.trigram_blocks,
        );
        if let Some((bytes, sha)) = sync_manifest_router(out)? {
            println!("Updated {}/manifest.json router ({bytes} bytes, sha256={sha})", out.display());
        }
        return Ok(());
    }
    let opts = TxgPackOptions {
        format_version,
        compression,
    };
    let report = pack_directory_to_txg_with_opts(from, out, filter.as_deref(), jobs, opts)?;
    if report.router.is_some() {
        let _ = sync_manifest_router(out)?;
    }
    println!(
        "Packed {} TXG v{} ({:?}) shard(s) + router.txg into {} in {:.2}s ({:.2} MB total)",
        report.shards.len(),
        format_version,
        compression,
        out.display(),
        report.elapsed_secs,
        report.total_bytes as f64 / 1e6,
    );
    if let Some(ref r) = report.router {
        println!(
            "  router.txg : {:7.2} MB | root={:.1} KB ({:.1} KB raw) | attrs={} ({} blks) | admins={} ({} blks) | hot={} blks | trigrams={} blks",
            r.file_bytes as f64 / 1e6,
            r.root_comp_bytes as f64 / 1024.0,
            r.root_raw_bytes as f64 / 1024.0,
            r.total_attrs,
            r.attr_blocks,
            r.total_admins,
            r.admin_blocks,
            r.hot_place_blocks,
            r.trigram_blocks,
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

pub fn run_repack_txg(input: &Path, out: &Path, codec: &str, jobs: usize) -> Result<()> {
    let target_codec = parse_txg_codec(codec)?;
    let t0 = Instant::now();
    if input.is_file() {
        let (in_b, out_b, _) = repack_shard_codec(input, out, target_codec)?;
        println!(
            "Repacked {} -> {} ({:?}) in {:.2}s ({:.2} MB -> {:.2} MB, {:.2}x)",
            input.display(),
            out.display(),
            target_codec,
            t0.elapsed().as_secs_f64(),
            in_b as f64 / 1e6,
            out_b as f64 / 1e6,
            (out_b as f64) / (in_b.max(1) as f64),
        );
        return Ok(());
    }

    let in_shards = input.join("shards");
    let out_shards = out.join("shards");
    std::fs::create_dir_all(&out_shards)?;
    let mut shard_files: Vec<std::path::PathBuf> = std::fs::read_dir(&in_shards)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("txg"))
        .collect();
    shard_files.sort();

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .build()?;
    let results: Result<Vec<(String, u64, u64, u32)>> = pool.install(|| {
        shard_files
            .par_iter()
            .map(|p| {
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("shard.txg");
                let rel = format!("shards/{fname}");
                let dst = out_shards.join(fname);
                let (ib, ob, new_root_end) = repack_shard_codec(p, &dst, target_codec)?;
                Ok((rel, ib, ob, new_root_end))
            })
            .collect()
    });
    let rows = results?;
    let mut updated_ends = std::collections::HashMap::with_capacity(rows.len());
    let mut total_in = 0u64;
    let mut total_out = 0u64;
    for (rel, ib, ob, end) in rows {
        total_in += ib;
        total_out += ob;
        updated_ends.insert(rel, end);
    }

    let in_router = input.join("router.txg");
    if in_router.exists() {
        let (rib, rob) =
            repack_router_codec(&in_router, &out.join("router.txg"), target_codec, &updated_ends)?;
        total_in += rib;
        total_out += rob;
    }

    println!(
        "Repacked {} shard(s) + router.txg -> {} ({:?}) in {:.2}s ({:.2} MB -> {:.2} MB, {:.2}x)",
        updated_ends.len(),
        out.display(),
        target_codec,
        t0.elapsed().as_secs_f64(),
        total_in as f64 / 1e6,
        total_out as f64 / 1e6,
        (total_out as f64) / (total_in.max(1) as f64),
    );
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
                let resp = search_sync(cache, &wrapper, &target, q, &opts)?;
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
                    direction: None,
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
        let http = HttpRangeSource::new(base)?;
        execute(&http, &mut cache)?
    } else {
        let p = Path::new(source_spec);
        let base = if p.file_name().and_then(|s| s.to_str()) == Some("router.txg") {
            p.parent().unwrap_or(Path::new("."))
        } else {
            p
        };
        let fs = MmapRangeSource::new(base);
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

/// If `<out>/manifest.json` exists alongside `<out>/router.txg`, refresh `router.bytes` and
/// `router.sha256` atomically so local repacks never leave `manifest.json` stale.
fn sync_manifest_router(out: &Path) -> Result<Option<(u64, String)>> {
    let manifest_path = out.join("manifest.json");
    let router_path = out.join("router.txg");
    if !manifest_path.is_file() || !router_path.is_file() {
        return Ok(None);
    }
    let (bytes, sha) = sha256_file(&router_path)?;
    let raw = std::fs::read_to_string(&manifest_path)?;
    let mut doc: serde_json::Value = serde_json::from_str(&raw)?;
    if let Some(router_obj) = doc.get_mut("router").and_then(|v| v.as_object_mut()) {
        router_obj.insert("bytes".to_string(), serde_json::json!(bytes));
        router_obj.insert("sha256".to_string(), serde_json::json!(sha));
        let tmp_path = out.join("manifest.json.tmp");
        std::fs::write(&tmp_path, format!("{}\n", serde_json::to_string_pretty(&doc)?))?;
        std::fs::rename(&tmp_path, &manifest_path)?;
        return Ok(Some((bytes, sha)));
    }
    Ok(None)
}

fn sha256_file(path: &Path) -> Result<(u64, String)> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hasher.finalize_hex()))
}

struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bits: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bits: 0,
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k_i, &w_i) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(k_i).wrapping_add(w_i);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_bits = self.total_bits.wrapping_add((data.len() as u64) * 8);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let blk = self.buf;
                self.compress(&blk);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut blk = [0u8; 64];
            blk.copy_from_slice(&data[..64]);
            self.compress(&blk);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bits = self.total_bits;
        let rem = self.buf_len;
        let pad_len = if rem < 56 { 56 - rem } else { 120 - rem };
        let mut tail = Vec::with_capacity(pad_len + 8);
        tail.push(0x80);
        tail.resize(pad_len, 0);
        tail.extend_from_slice(&bits.to_be_bytes());
        self.update(&tail);
        let mut hex = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_vectors() {
        let h_empty = Sha256::new().finalize_hex();
        assert_eq!(
            h_empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let mut h_abc = Sha256::new();
        h_abc.update(b"abc");
        assert_eq!(
            h_abc.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
