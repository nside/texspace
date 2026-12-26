//! Planet & regional shard pull/update client with SHA-256 verification and incremental diffs.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use texspace_index::shard::build_router_db;
use texspace_index::ShardInput;

#[derive(serde::Deserialize)]
struct PullArtifact {
    path: String,
    raw_bytes: u64,
    compressed_bytes: u64,
    sha256: String,
}

#[derive(serde::Deserialize)]
struct PullShardEntry {
    core: PullArtifact,
    #[serde(default)]
    buildings: Option<PullArtifact>,
    #[serde(default)]
    parcels: Option<PullArtifact>,
}

#[derive(serde::Deserialize)]
struct PullManifest {
    release: String,
    mirrors: Vec<String>,
    presets: std::collections::BTreeMap<String, Vec<String>>,
    router: Option<PullArtifact>,
    #[serde(default)]
    geoip: Option<PullArtifact>,
    #[serde(default)]
    tz: Option<PullArtifact>,
    shards: std::collections::BTreeMap<String, PullShardEntry>,
}

pub(crate) const DEFAULT_MANIFEST_URL: &str = "https://shards.texspace.dev/latest.json";
pub(crate) const DEFAULT_TXG_MANIFEST_URL: &str = "https://shards.texspace.dev/txg/v4/manifest.json";
const LOCAL_STATE_FILENAME: &str = ".texspace-manifest.json";

#[derive(Debug, Clone, serde::Deserialize)]
struct TxgArtifact {
    path: String,
    bytes: u64,
    #[serde(default)]
    sha256: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct TxgShardEntry {
    id: String,
    path: String,
    bytes: u64,
    #[serde(default)]
    sha256: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct TxgManifest {
    #[serde(default)]
    format: String,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    base_url: String,
    router: TxgArtifact,
    shards: Vec<TxgShardEntry>,
    #[serde(default)]
    sidecars: Vec<TxgArtifact>,
    #[serde(default)]
    #[allow(dead_code)]
    total_bytes: u64,
    #[serde(default)]
    presets: std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LocalPullState {
    schema_version: u32,
    #[serde(default)]
    format: String,
    release: String,
    manifest_url: String,
    #[serde(default)]
    preset: Option<String>,
    shards: Vec<String>,
    #[serde(default)]
    with_buildings: bool,
    #[serde(default)]
    with_parcels: bool,
    #[serde(default)]
    with_geoip: bool,
    #[serde(default)]
    with_tz: bool,
    /// Relative artifact key (e.g. `"router.txg"`, `"shards/us_ca.txg"`, `"router.db"`, `"geoip.db"`)
    /// -> verified remote SHA-256 hex digest.
    #[serde(default)]
    files: std::collections::BTreeMap<String, String>,
}

fn load_local_pull_state(dir: &std::path::Path) -> Result<Option<LocalPullState>> {
    let path = dir.join(LOCAL_STATE_FILENAME);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)
        .with_context(|| format!("reading local pull state {}", path.display()))?;
    let state: LocalPullState = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing local pull state {}", path.display()))?;
    Ok(Some(state))
}

fn save_local_pull_state(dir: &std::path::Path, state: &LocalPullState) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(LOCAL_STATE_FILENAME);
    let tmp = dir.join(format!("{LOCAL_STATE_FILENAME}.tmp"));
    let json = serde_json::to_vec_pretty(state)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Infer installed shards & optional sidecars for directories created before `.texspace-manifest.json` existed.
fn infer_local_pull_state(dir: &std::path::Path, manifest_url: &str) -> Result<LocalPullState> {
    let mut shards = Vec::new();
    let mut with_buildings = false;
    let mut with_parcels = false;
    let shards_dir = dir.join("shards");
    if shards_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let sdir = entry.path();
            if sdir.is_dir() && sdir.join("core.db").exists() {
                shards.push(entry.file_name().to_string_lossy().into_owned());
                if sdir.join("buildings.db").exists() {
                    with_buildings = true;
                }
                if sdir.join("parcels.db").exists() {
                    with_parcels = true;
                }
            }
        }
    }
    Ok(LocalPullState {
        schema_version: 1,
        format: "sqlite".to_string(),
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: None,
        shards,
        with_buildings,
        with_parcels,
        with_geoip: dir.join("geoip.db").exists(),
        with_tz: dir.join("tz.db").exists(),
        files: std::collections::BTreeMap::new(),
    })
}

fn read_manifest_bytes(manifest_url: &str) -> Result<Vec<u8>> {
    if let Some(local) = manifest_url.strip_prefix("file://") {
        std::fs::read(local).with_context(|| format!("reading local manifest {local}"))
    } else if !manifest_url.starts_with("http://") && !manifest_url.starts_with("https://") {
        std::fs::read(manifest_url)
            .with_context(|| format!("reading local manifest {manifest_url}"))
    } else {
        let manifest_out = std::process::Command::new("curl")
            .args(["-fsSL", "--compressed", manifest_url])
            .output()
            .context("failed to run `curl` (install curl to use `texspace pull` / `update`)")?;
        anyhow::ensure!(
            manifest_out.status.success(),
            "failed to fetch manifest {}: {}",
            manifest_url,
            String::from_utf8_lossy(&manifest_out.stderr).trim()
        );
        Ok(manifest_out.stdout)
    }
}

fn fetch_pull_manifest(manifest_url: &str) -> Result<(PullManifest, String)> {
    let raw = read_manifest_bytes(manifest_url)?;
    let manifest: PullManifest =
        serde_json::from_slice(&raw).context("parsing remote manifest.json")?;
    let base_url = manifest
        .mirrors
        .first()
        .map(|m| m.trim_end_matches('/').to_string())
        .unwrap_or_else(|| {
            manifest_url
                .rsplit_once('/')
                .map(|(prefix, _)| format!("{prefix}/{}", manifest.release))
                .unwrap_or_else(|| manifest_url.to_string())
        });
    Ok((manifest, base_url))
}

fn fetch_txg_manifest(manifest_url: &str) -> Result<(TxgManifest, String)> {
    let raw = read_manifest_bytes(manifest_url)?;
    let manifest: TxgManifest =
        serde_json::from_slice(&raw).context("parsing TXG v4 manifest.json")?;
    let base_url = if !manifest.base_url.trim().is_empty() {
        manifest.base_url.trim_end_matches('/').to_string()
    } else {
        manifest_url
            .rsplit_once('/')
            .map(|(prefix, _)| prefix.trim_end_matches('/').to_string())
            .unwrap_or_else(|| manifest_url.to_string())
    };
    Ok((manifest, base_url))
}

fn txg_effective_release(manifest: &TxgManifest) -> String {
    if let Some(ref rel) = manifest.release {
        if !rel.trim().is_empty() {
            return rel.trim().to_string();
        }
    }
    let fmt = if manifest.format.is_empty() {
        "txg-v4"
    } else {
        manifest.format.as_str()
    };
    if manifest.router.sha256.len() >= 12 {
        format!("{fmt}@{}", &manifest.router.sha256[..12])
    } else if !manifest.prefix.is_empty() {
        manifest.prefix.clone()
    } else {
        fmt.to_string()
    }
}

fn txg_presets_for_manifest(
    manifest: &TxgManifest,
) -> std::collections::BTreeMap<String, Vec<String>> {
    if !manifest.presets.is_empty() {
        return manifest.presets.clone();
    }
    let all_ids: Vec<String> = {
        let mut v: Vec<String> = manifest.shards.iter().map(|s| s.id.clone()).collect();
        v.sort();
        v
    };
    let present: std::collections::HashSet<&str> = all_ids.iter().map(String::as_str).collect();
    let keep = |ids: &[&str]| -> Vec<String> {
        ids.iter()
            .copied()
            .filter(|id| present.contains(*id))
            .map(str::to_string)
            .collect()
    };
    let by_prefix = |prefixes: &[&str]| -> Vec<String> {
        all_ids
            .iter()
            .filter(|id| prefixes.iter().any(|p| id.starts_with(p)))
            .cloned()
            .collect()
    };

    let mut presets = std::collections::BTreeMap::new();
    for single in ["us_ca", "us_hi", "us_ny"] {
        if present.contains(single) {
            presets.insert(single.to_string(), vec![single.to_string()]);
        }
    }
    let ca = by_prefix(&["ca_"]);
    if !ca.is_empty() {
        presets.insert("ca".to_string(), ca);
    }
    let gb = by_prefix(&["gb_"]);
    if !gb.is_empty() {
        presets.insert("gb".to_string(), gb);
    }
    let us = by_prefix(&["us_"]);
    if !us.is_empty() {
        presets.insert("us".to_string(), us);
    }
    let eu = keep(&[
        "at_at", "be_lu", "ch_li", "cz_sk_hu", "de_be", "de_bw", "de_by", "de_central",
        "de_north", "de_nw", "dk_fi_is", "es_pt", "eu_balkans", "eu_baltics", "eu_east",
        "fr_center", "fr_east", "fr_idf", "fr_north", "fr_south", "fr_west", "gb_eng_n",
        "gb_eng_w", "gb_lon", "gb_nir", "gb_sct", "ie_ie", "it_it", "nl_nl", "pl_pl",
        "ru_east", "ru_west", "se_no",
    ]);
    if !eu.is_empty() {
        presets.insert("eu".to_string(), eu);
    }
    let apac = keep(&[
        "asia_central", "asia_pk_ir", "au_nsw", "au_qld", "au_vic", "au_west", "cn_east",
        "cn_north", "cn_south", "cn_west", "in_east", "in_north", "in_south", "jp_chubu",
        "jp_kansai", "jp_kanto", "jp_north", "jp_west", "kr_kr", "nz_nz", "sea_id_ph",
        "sea_th_vn", "sg_my", "tw_hk_mo",
    ]);
    if !apac.is_empty() {
        presets.insert("apac".to_string(), apac);
    }
    let mut americas = keep(&[
        "ar_uy_cl", "br_other", "br_se", "co_pe_ec", "latam_central", "mx_mx",
    ]);
    americas.extend(by_prefix(&["ca_", "us_"]));
    americas.sort();
    americas.dedup();
    if !americas.is_empty() {
        presets.insert("americas".to_string(), americas);
    }
    if !all_ids.is_empty() {
        presets.insert("planet".to_string(), all_ids);
    }
    presets
}

fn download_txg_artifact(
    base_url: &str,
    dest: &std::path::Path,
    art: &TxgArtifact,
) -> Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp = dest.with_extension("txg.part");
    let url = format!("{base_url}/{}", art.path);

    if let Some(local_src) = url.strip_prefix("file://") {
        std::fs::copy(local_src, &tmp)
            .with_context(|| format!("copying local TXG artifact {local_src}"))?;
    } else if !url.starts_with("http://") && !url.starts_with("https://") {
        std::fs::copy(&url, &tmp)
            .with_context(|| format!("copying local TXG artifact {url}"))?;
    } else {
        let fetch_url = if !art.sha256.is_empty() && !url.contains('?') {
            let tag: String = art.sha256.chars().take(12).collect();
            format!("{url}?v={tag}")
        } else {
            url.clone()
        };
        let st = std::process::Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&tmp)
            .arg(&fetch_url)
            .status()
            .with_context(|| format!("downloading {fetch_url}"))?;
        anyhow::ensure!(st.success(), "curl failed for {fetch_url}");
    }

    if let Err(e) = verify_sha256(&tmp, &art.sha256) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

fn pull_geoip_sidecar(out_dir: &std::path::Path, force: bool) -> Result<Option<(String, String)>> {
    let (sql_manifest, sql_base) = fetch_pull_manifest(DEFAULT_MANIFEST_URL)
        .context("fetching geoip.db metadata from official mirror")?;
    let Some(geoip_art) = sql_manifest.geoip.as_ref() else {
        eprintln!("warning: remote manifest does not include geoip.db");
        return Ok(None);
    };
    let dest = out_dir.join("geoip.db");
    if !force && dest.metadata().map(|m| m.len()).ok() == Some(geoip_art.raw_bytes) {
        println!(
            "  [cached] {:<28} ({:.1} MB)",
            "geoip.db",
            geoip_art.raw_bytes as f64 / 1e6
        );
        return Ok(Some(("geoip.db".to_string(), geoip_art.sha256.clone())));
    }
    ensure_zstd_available()?;
    download_and_install_artifact(&sql_base, "geoip.db", &dest, geoip_art)?;
    println!(
        "  [ok] {:<28} ({:.1} MB -> {:.1} MB)",
        "geoip.db",
        geoip_art.compressed_bytes as f64 / 1e6,
        geoip_art.raw_bytes as f64 / 1e6
    );
    Ok(Some(("geoip.db".to_string(), geoip_art.sha256.clone())))
}

fn infer_local_txg_state(dir: &std::path::Path, manifest_url: &str) -> Result<LocalPullState> {
    let mut shards = Vec::new();
    let shards_dir = dir.join("shards");
    if shards_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if p.is_file()
                && p.extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("txg"))
            {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    shards.push(stem.to_string());
                }
            }
        }
    }
    Ok(LocalPullState {
        schema_version: 1,
        format: "txg-v4".to_string(),
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: None,
        shards,
        with_buildings: false,
        with_parcels: false,
        with_geoip: dir.join("geoip.db").exists(),
        with_tz: dir.join("tz.txg").exists(),
        files: std::collections::BTreeMap::new(),
    })
}

fn is_local_txg_install(dir: &std::path::Path, state: Option<&LocalPullState>) -> bool {
    if let Some(st) = state {
        if st.format == "txg-v4" || st.manifest_url.contains("/txg/") {
            return true;
        }
    }
    if dir.join("router.txg").is_file() {
        return true;
    }
    if !dir.join("router.db").is_file() {
        let shards_dir = dir.join("shards");
        if let Ok(entries) = std::fs::read_dir(&shards_dir) {
            for e in entries.flatten() {
                if e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case("txg"))
                {
                    return true;
                }
            }
        }
    }
    false
}

struct PlannedTxgArtifact {
    rel_key: String,
    dest: PathBuf,
    art: TxgArtifact,
    reason: &'static str,
}

fn plan_txg_updates(
    dir: &std::path::Path,
    state: &LocalPullState,
    selected_shards: &[String],
    include_router: bool,
    manifest: &TxgManifest,
    force: bool,
) -> (Vec<PlannedTxgArtifact>, Vec<(String, String)>) {
    let shard_map: std::collections::HashMap<&str, &TxgShardEntry> = manifest
        .shards
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let mut desired: Vec<TxgArtifact> = Vec::new();
    if include_router {
        desired.push(manifest.router.clone());
    }
    for sc in &manifest.sidecars {
        desired.push(sc.clone());
    }
    for sid in selected_shards {
        if let Some(se) = shard_map.get(sid.as_str()) {
            desired.push(TxgArtifact {
                path: se.path.clone(),
                bytes: se.bytes,
                sha256: se.sha256.clone(),
            });
        }
    }

    let mut to_download = Vec::new();
    let mut up_to_date = Vec::new();
    for art in desired {
        let rel_key = art.path.clone();
        let dest = dir.join(&rel_key);
        let local_size = dest.metadata().map(|m| m.len()).ok();
        let recorded_sha = state.files.get(&rel_key).map(String::as_str);
        if !force {
            match (local_size, recorded_sha) {
                (Some(sz), Some(sha)) if sz == art.bytes && sha == art.sha256 => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                (Some(sz), None) if state.release.is_empty() && sz == art.bytes => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                _ => {}
            }
        }
        let reason = if force {
            "forced"
        } else if local_size.is_none() {
            "new"
        } else if recorded_sha.is_some_and(|sha| sha != art.sha256) {
            "changed"
        } else {
            "size-mismatch"
        };
        to_download.push(PlannedTxgArtifact {
            rel_key,
            dest,
            art,
            reason,
        });
    }
    (to_download, up_to_date)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_pull_txg(
    target: &str,
    out_dir: &std::path::Path,
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    dry_run: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let (manifest, base_url) = fetch_txg_manifest(manifest_url)?;
    let presets = txg_presets_for_manifest(&manifest);
    let shard_map: std::collections::HashMap<&str, &TxgShardEntry> = manifest
        .shards
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let release_label = txg_effective_release(&manifest);
    let sidecars_bytes: u64 = manifest.sidecars.iter().map(|s| s.bytes).sum();

    if list_only {
        println!(
            "texspace TXG v4 ({} | {} shards, zero-SQLite mmap & HTTP-Range ready)\nMirror: {}\n",
            release_label,
            manifest.shards.len(),
            base_url
        );
        println!(
            "{:<12} {:>6} {:>14} {:>26}",
            "Preset", "Shards", "Download Size", "Notes"
        );
        println!("{}", "-".repeat(64));
        for (name, sids) in &presets {
            let shard_bytes: u64 = sids
                .iter()
                .filter_map(|s| shard_map.get(s.as_str()))
                .map(|e| e.bytes)
                .sum();
            let needs_router = sids.len() > 1;
            let total = shard_bytes
                + sidecars_bytes
                + if needs_router { manifest.router.bytes } else { 0 };
            let note = if needs_router {
                "shards + router.txg + tz"
            } else {
                "single shard + tz (no router)"
            };
            println!(
                "{:<12} {:>6} {:>11.2} GB   {}",
                name,
                sids.len(),
                total as f64 / 1e9,
                note
            );
        }
        println!(
            "\nIncluded sidecars ({:.1} MB total): {}",
            sidecars_bytes as f64 / 1e6,
            manifest
                .sidecars
                .iter()
                .map(|s| s.path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        println!("Optional --with-geoip: also pulls offline geoip.db (~60 MB) for IP geolocation/focus.");
        println!("Legacy SQLite shards: pass `--sqlite` if you specifically need `.db` files.");
        return Ok(());
    }

    if with_buildings || with_parcels {
        eprintln!(
            "note: TXG v4 shards already embed building-snapped rooftops and ranged parcel data; --with-buildings/--with-parcels are only needed with --sqlite"
        );
    }

    let pieces: Vec<&str> = target
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let single_preset = if pieces.len() == 1 && presets.contains_key(pieces[0]) {
        Some(pieces[0].to_string())
    } else {
        None
    };
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for piece in pieces {
        if let Some(preset) = presets.get(piece) {
            for sid in preset {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        } else if shard_map.contains_key(piece) {
            if seen.insert(piece.to_string()) {
                selected.push(piece.to_string());
            }
        } else {
            bail!(
                "unknown preset or shard `{piece}` — run `texspace pull --list` to inspect available targets"
            );
        }
    }
    anyhow::ensure!(!selected.is_empty(), "no shards selected");

    let existing_state = load_local_pull_state(out_dir)?.unwrap_or_else(|| LocalPullState {
        schema_version: 1,
        format: "txg-v4".to_string(),
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.clone(),
        shards: Vec::new(),
        with_buildings: false,
        with_parcels: false,
        with_geoip: false,
        with_tz: true,
        files: std::collections::BTreeMap::new(),
    });

    let mut merged_shards = existing_state.shards.clone();
    for sid in &selected {
        if !merged_shards.contains(sid) {
            merged_shards.push(sid.clone());
        }
    }
    merged_shards.sort();

    let include_router = merged_shards.len() > 1 || out_dir.join("router.txg").is_file();
    let (to_download, up_to_date) = plan_txg_updates(
        out_dir,
        &existing_state,
        &selected,
        include_router,
        &manifest,
        force,
    );

    let total_bytes: u64 = to_download.iter().map(|p| p.art.bytes).sum();
    println!(
        "Pulling texspace TXG v4 ({} | {} shard(s): {} file(s) to download [{:.2} GB], {} cached) -> {}",
        release_label,
        selected.len(),
        to_download.len(),
        total_bytes as f64 / 1e9,
        up_to_date.len(),
        out_dir.display()
    );

    if dry_run {
        for plan in &to_download {
            println!(
                "  [{:<13}] {:<28} ({:.1} MB)",
                plan.reason,
                plan.rel_key,
                plan.art.bytes as f64 / 1e6
            );
        }
        if with_geoip {
            println!("  [sidecar      ] {:<28} (~60 MB zstd -> geoip.db)", "geoip.db");
        }
        return Ok(());
    }

    let mut next_state = LocalPullState {
        schema_version: 1,
        format: "txg-v4".to_string(),
        release: release_label.clone(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.or(existing_state.preset),
        shards: merged_shards,
        with_buildings: false,
        with_parcels: false,
        with_geoip: existing_state.with_geoip || with_geoip,
        with_tz: true,
        files: existing_state.files,
    };
    for (rel_key, sha) in &up_to_date {
        next_state.files.insert(rel_key.clone(), sha.clone());
    }
    let state_lock = std::sync::Mutex::new(next_state);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_txg_artifact(&base_url, &plan.dest, &plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(out_dir, &st);
                }
                println!(
                    "  [ok] {:<28} ({:.1} MB)",
                    plan.rel_key,
                    plan.art.bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let mut final_state = state_lock.into_inner().unwrap();
    if with_geoip {
        if let Some((k, sha)) = pull_geoip_sidecar(out_dir, force)? {
            final_state.files.insert(k, sha);
        }
    }
    save_local_pull_state(out_dir, &final_state)?;

    println!(
        "\nReady in {:.1}s! Query or serve directly via zero-SQLite mmap:\n  texspace serve --db {}\n  texspace update --db {}",
        t0.elapsed().as_secs_f64(),
        out_dir.display(),
        out_dir.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_update_txg(
    db_dir: &std::path::Path,
    check_only: bool,
    with_geoip: bool,
    manifest_override: Option<&str>,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let mut state = match load_local_pull_state(db_dir)? {
        Some(s) => s,
        None => infer_local_txg_state(
            db_dir,
            manifest_override.unwrap_or(DEFAULT_TXG_MANIFEST_URL),
        )?,
    };
    let manifest_url = manifest_override
        .map(str::to_string)
        .unwrap_or_else(|| {
            if state.manifest_url.is_empty() {
                DEFAULT_TXG_MANIFEST_URL.to_string()
            } else {
                state.manifest_url.clone()
            }
        });
    let (manifest, base_url) = fetch_txg_manifest(&manifest_url)?;
    let presets = txg_presets_for_manifest(&manifest);
    let valid_ids: std::collections::HashSet<&str> =
        manifest.shards.iter().map(|s| s.id.as_str()).collect();
    let release_label = txg_effective_release(&manifest);

    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(ref preset_name) = state.preset {
        if let Some(preset_sids) = presets.get(preset_name) {
            for sid in preset_sids {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        }
    }
    for sid in &state.shards {
        if valid_ids.contains(sid.as_str()) && seen.insert(sid.clone()) {
            selected.push(sid.clone());
        }
    }
    selected.sort();
    anyhow::ensure!(
        !selected.is_empty(),
        "no TXG shards found in `{}` — run `texspace pull <preset> --out {}` first",
        db_dir.display(),
        db_dir.display()
    );

    let include_router = selected.len() > 1 || db_dir.join("router.txg").is_file();
    let (to_download, up_to_date) =
        plan_txg_updates(db_dir, &state, &selected, include_router, &manifest, force);

    let prev_release = if state.release.is_empty() {
        "untracked".to_string()
    } else {
        state.release.clone()
    };
    let dl_bytes: u64 = to_download.iter().map(|p| p.art.bytes).sum();
    println!(
        "texspace update (TXG v4): {} ({} -> {}) | {} to update ({:.2} GB), {} up-to-date",
        db_dir.display(),
        prev_release,
        release_label,
        to_download.len(),
        dl_bytes as f64 / 1e9,
        up_to_date.len()
    );

    if check_only {
        for p in &to_download {
            println!(
                "  [{:<13}] {:<28} ({:.1} MB)",
                p.reason,
                p.rel_key,
                p.art.bytes as f64 / 1e6
            );
        }
        if to_download.is_empty() {
            println!("Already up-to-date!");
        }
        return Ok(());
    }

    let eff_geoip = state.with_geoip || with_geoip;
    state.format = "txg-v4".to_string();
    state.manifest_url = manifest_url;
    state.shards = selected;
    state.with_geoip = eff_geoip;
    state.with_tz = true;
    for (rel_key, sha) in up_to_date {
        state.files.insert(rel_key, sha);
    }

    if to_download.is_empty() {
        state.release = release_label;
        if eff_geoip && (!db_dir.join("geoip.db").exists() || force) {
            if let Some((k, sha)) = pull_geoip_sidecar(db_dir, force)? {
                state.files.insert(k, sha);
            }
        }
        save_local_pull_state(db_dir, &state)?;
        println!("Already up-to-date ({:.2}s).", t0.elapsed().as_secs_f64());
        return Ok(());
    }

    let state_lock = std::sync::Mutex::new(state);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_txg_artifact(&base_url, &plan.dest, &plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(db_dir, &st);
                }
                println!(
                    "  [updated:{:<7}] {:<28} ({:.1} MB)",
                    plan.reason,
                    plan.rel_key,
                    plan.art.bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let mut final_state = state_lock.into_inner().unwrap();
    final_state.release = release_label.clone();
    if eff_geoip && (!db_dir.join("geoip.db").exists() || force) {
        if let Some((k, sha)) = pull_geoip_sidecar(db_dir, force)? {
            final_state.files.insert(k, sha);
        }
    }
    save_local_pull_state(db_dir, &final_state)?;

    println!(
        "\nUpdated {} TXG v4 file(s) to {} in {:.1}s!",
        to_download.len(),
        release_label,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

pub(crate) fn ensure_zstd_available() -> Result<()> {
    let zstd_ok = std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        zstd_ok,
        "`zstd` binary not found in PATH (install via `brew install zstd` or `apt install zstd`)"
    );
    Ok(())
}

fn download_and_install_artifact(
    base_url: &str,
    label: &str,
    dest: &std::path::Path,
    art: &PullArtifact,
) -> Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp_zst = dest.with_extension("db.zst.part");
    let tmp_db = dest.with_extension("db.part");
    let url = format!("{base_url}/{}", art.path);

    if let Some(local_src) = url.strip_prefix("file://") {
        std::fs::copy(local_src, &tmp_zst)
            .with_context(|| format!("copying local artifact {local_src}"))?;
    } else if !url.starts_with("http://") && !url.starts_with("https://") {
        std::fs::copy(&url, &tmp_zst).with_context(|| format!("copying local artifact {url}"))?;
    } else {
        // Append a content-hash query tag so immutable CDN edge caches never serve a stale blob
        // after an in-place shard refresh under the same release prefix.
        let fetch_url = if !art.sha256.is_empty() && !url.contains('?') {
            let tag: String = art.sha256.chars().take(12).collect();
            format!("{url}?v={tag}")
        } else {
            url.clone()
        };
        let st = std::process::Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&tmp_zst)
            .arg(&fetch_url)
            .status()
            .with_context(|| format!("downloading {fetch_url}"))?;
        anyhow::ensure!(st.success(), "curl failed for {fetch_url}");
    }

    if let Err(e) = verify_sha256(&tmp_zst, &art.sha256) {
        let _ = std::fs::remove_file(&tmp_zst);
        return Err(e);
    }

    let st_dec = std::process::Command::new("zstd")
        .args(["-d", "-f", "-q"])
        .arg(&tmp_zst)
        .arg("-o")
        .arg(&tmp_db)
        .status()
        .context("running zstd decompress")?;
    let _ = std::fs::remove_file(&tmp_zst);
    if !st_dec.success() {
        let _ = std::fs::remove_file(&tmp_db);
        bail!("zstd decompression failed for {label}");
    }
    std::fs::rename(&tmp_db, dest)?;
    Ok(())
}

fn rebuild_local_router_atomic(out_dir: &std::path::Path) -> Result<()> {
    let shards_dir = out_dir.join("shards");
    let mut inputs = Vec::new();
    if shards_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let sdir = entry.path();
            let core = sdir.join("core.db");
            if sdir.is_dir() && core.exists() {
                let parcels_db = sdir.join("parcels.db");
                inputs.push(ShardInput {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    core_path: core,
                    parcels_path: parcels_db.exists().then_some(parcels_db),
                });
            }
        }
    }
    let router_out = out_dir.join("router.db");
    let router_tmp = out_dir.join("router.db.part");
    let _ = std::fs::remove_file(&router_tmp);
    let rep = build_router_db(&inputs, &router_tmp)?;
    std::fs::rename(&router_tmp, &router_out)?;
    println!(
        "Built local router.db ({:.1} MB, {} shards) in {:.2}s",
        rep.db_size_bytes as f64 / (1024.0 * 1024.0),
        rep.shards,
        rep.elapsed_secs
    );
    Ok(())
}

struct PlannedArtifact<'a> {
    rel_key: String,
    label: String,
    dest: PathBuf,
    art: &'a PullArtifact,
    reason: &'static str,
}

fn collect_desired_artifacts<'a>(
    dir: &std::path::Path,
    selected: &[String],
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    manifest: &'a PullManifest,
) -> (bool, Vec<(String, String, PathBuf, &'a PullArtifact)>) {
    let full_planet = selected.len() == manifest.shards.len() && manifest.router.is_some();
    let mut out = Vec::new();
    if full_planet {
        if let Some(router_art) = manifest.router.as_ref() {
            out.push((
                "router.db".to_string(),
                "router.db".to_string(),
                dir.join("router.db"),
                router_art,
            ));
        }
    }
    if with_geoip {
        if let Some(geoip_art) = manifest.geoip.as_ref() {
            out.push((
                "geoip.db".to_string(),
                "geoip.db".to_string(),
                dir.join("geoip.db"),
                geoip_art,
            ));
        }
    }
    if with_tz {
        if let Some(tz_art) = manifest.tz.as_ref() {
            out.push((
                "tz.db".to_string(),
                "tz.db".to_string(),
                dir.join("tz.db"),
                tz_art,
            ));
        }
    }
    for sid in selected {
        if let Some(entry) = manifest.shards.get(sid) {
            out.push((
                format!("shards/{sid}/core.db"),
                format!("{sid}/core.db"),
                dir.join("shards").join(sid).join("core.db"),
                &entry.core,
            ));
            if with_buildings {
                if let Some(bldg) = entry.buildings.as_ref() {
                    out.push((
                        format!("shards/{sid}/buildings.db"),
                        format!("{sid}/buildings.db"),
                        dir.join("shards").join(sid).join("buildings.db"),
                        bldg,
                    ));
                }
            }
            if with_parcels {
                if let Some(parcels) = entry.parcels.as_ref() {
                    out.push((
                        format!("shards/{sid}/parcels.db"),
                        format!("{sid}/parcels.db"),
                        dir.join("shards").join(sid).join("parcels.db"),
                        parcels,
                    ));
                }
            }
        }
    }
    (full_planet, out)
}

#[allow(clippy::too_many_arguments)]
fn plan_incremental_updates<'a>(
    dir: &std::path::Path,
    state: &LocalPullState,
    selected: &[String],
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    manifest: &'a PullManifest,
    force: bool,
) -> (bool, Vec<PlannedArtifact<'a>>, Vec<(String, String)>) {
    let (full_planet, desired) = collect_desired_artifacts(
        dir,
        selected,
        with_buildings,
        with_parcels,
        with_geoip,
        with_tz,
        manifest,
    );
    let mut to_download = Vec::new();
    let mut up_to_date: Vec<(String, String)> = Vec::new();
    for (rel_key, label, dest, art) in desired {
        let local_size = dest.metadata().map(|m| m.len()).ok();
        let recorded_sha = state.files.get(&rel_key).map(String::as_str);
        if !force {
            match (local_size, recorded_sha) {
                (Some(sz), Some(sha)) if sz == art.raw_bytes && sha == art.sha256 => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                // Seamless first migration for directories created before `.texspace-manifest.json` existed.
                (Some(sz), None) if state.release.is_empty() && sz == art.raw_bytes => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                _ => {}
            }
        }
        let reason = if force {
            "forced"
        } else if local_size.is_none() {
            "new"
        } else if recorded_sha.is_some_and(|sha| sha != art.sha256) {
            "changed"
        } else {
            "size-mismatch"
        };
        to_download.push(PlannedArtifact {
            rel_key,
            label,
            dest,
            art,
            reason,
        });
    }
    (full_planet, to_download, up_to_date)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_pull(
    target: &str,
    out_dir: &std::path::Path,
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let (manifest, base_url) = fetch_pull_manifest(manifest_url)?;

    if list_only {
        println!(
            "texspace release {} ({} shards available)\nMirror: {}\n",
            manifest.release,
            manifest.shards.len(),
            base_url
        );
        println!(
            "{:<12} {:>6} {:>12} {:>14} {:>12}",
            "Preset", "Shards", "Core (zstd)", "+Buildings", "+Parcels"
        );
        println!("{}", "-".repeat(62));
        for (name, sids) in &manifest.presets {
            let core_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .map(|e| e.core.compressed_bytes)
                .sum();
            let bldg_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .filter_map(|e| e.buildings.as_ref())
                .map(|b| b.compressed_bytes)
                .sum();
            let parcel_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .filter_map(|e| e.parcels.as_ref())
                .map(|p| p.compressed_bytes)
                .sum();
            let router_add = if name == "planet" {
                manifest.router.as_ref().map(|r| r.compressed_bytes).unwrap_or(0)
            } else {
                0
            };
            println!(
                "{:<12} {:>6} {:>9.2} GB {:>11.2} GB {:>9.2} GB",
                name,
                sids.len(),
                (core_zst + router_add) as f64 / 1e9,
                (core_zst + bldg_zst + router_add) as f64 / 1e9,
                parcel_zst as f64 / 1e9
            );
        }
        if let Some(g) = manifest.geoip.as_ref() {
            println!(
                "\nOptional --with-geoip: geoip.db ({:.1} MB zstd -> {:.1} MB)",
                g.compressed_bytes as f64 / 1e6,
                g.raw_bytes as f64 / 1e6
            );
        }
        if let Some(t) = manifest.tz.as_ref() {
            println!(
                "Optional --with-tz:    tz.db    ({:.1} MB zstd -> {:.1} MB)",
                t.compressed_bytes as f64 / 1e6,
                t.raw_bytes as f64 / 1e6
            );
        }
        return Ok(());
    }

    // Resolve presets + explicit shard IDs
    let pieces: Vec<&str> = target
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let single_preset = if pieces.len() == 1 && manifest.presets.contains_key(pieces[0]) {
        Some(pieces[0].to_string())
    } else {
        None
    };
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for piece in pieces {
        if let Some(preset) = manifest.presets.get(piece) {
            for sid in preset {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        } else if manifest.shards.contains_key(piece) {
            if seen.insert(piece.to_string()) {
                selected.push(piece.to_string());
            }
        } else {
            bail!(
                "unknown preset or shard `{piece}` — run `texspace pull --list` to inspect available targets"
            );
        }
    }
    anyhow::ensure!(!selected.is_empty(), "no shards selected");
    ensure_zstd_available()?;

    if with_geoip && manifest.geoip.is_none() {
        eprintln!("warning: manifest does not include geoip.db");
    }
    if with_tz && manifest.tz.is_none() {
        eprintln!("warning: manifest does not include tz.db");
    }

    let existing_state = load_local_pull_state(out_dir)?.unwrap_or_else(|| LocalPullState {
        schema_version: 1,
        format: "sqlite".to_string(),
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.clone(),
        shards: Vec::new(),
        with_buildings: false,
        with_parcels: false,
        with_geoip: false,
        with_tz: false,
        files: std::collections::BTreeMap::new(),
    });

    let (full_planet, to_download, up_to_date) = plan_incremental_updates(
        out_dir,
        &existing_state,
        &selected,
        with_buildings,
        with_parcels,
        with_geoip,
        with_tz,
        &manifest,
        force,
    );

    let total_zst: u64 = to_download.iter().map(|p| p.art.compressed_bytes).sum();
    let total_raw: u64 = to_download.iter().map(|p| p.art.raw_bytes).sum();
    println!(
        "Pulling texspace {} ({} shards: {} to download [{:.2} GB -> {:.2} GB], {} cached) -> {}",
        manifest.release,
        selected.len(),
        to_download.len(),
        total_zst as f64 / 1e9,
        total_raw as f64 / 1e9,
        up_to_date.len(),
        out_dir.display()
    );

    let mut merged_shards = existing_state.shards.clone();
    for sid in &selected {
        if !merged_shards.contains(sid) {
            merged_shards.push(sid.clone());
        }
    }
    merged_shards.sort();

    let mut next_state = LocalPullState {
        schema_version: 1,
        format: "sqlite".to_string(),
        release: manifest.release.clone(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.or(existing_state.preset),
        shards: merged_shards,
        with_buildings: existing_state.with_buildings || with_buildings,
        with_parcels: existing_state.with_parcels || with_parcels,
        with_geoip: existing_state.with_geoip || with_geoip,
        with_tz: existing_state.with_tz || with_tz,
        files: existing_state.files,
    };
    for (rel_key, sha) in &up_to_date {
        next_state.files.insert(rel_key.clone(), sha.clone());
    }
    let state_lock = std::sync::Mutex::new(next_state);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_and_install_artifact(&base_url, &plan.label, &plan.dest, plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(out_dir, &st);
                }
                println!(
                    "  [ok] {:<28} ({:.1} MB -> {:.1} MB)",
                    plan.label,
                    plan.art.compressed_bytes as f64 / 1e6,
                    plan.art.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let final_state = state_lock.into_inner().unwrap();
    save_local_pull_state(out_dir, &final_state)?;

    // For regional pulls, build a compact local router.db across all locally downloaded shards.
    if !full_planet {
        rebuild_local_router_atomic(out_dir)?;
    }

    println!(
        "\nReady in {:.1}s! Update anytime with:\n  texspace update --db {}",
        t0.elapsed().as_secs_f64(),
        out_dir.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_update(
    db_dir: &std::path::Path,
    check_only: bool,
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    prune_delta: bool,
    manifest_override: Option<&str>,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    anyhow::ensure!(
        db_dir.is_dir(),
        "directory `{}` does not exist — run `texspace pull <preset> --out {}` first",
        db_dir.display(),
        db_dir.display()
    );

    let loaded_state = load_local_pull_state(db_dir)?;
    if is_local_txg_install(db_dir, loaded_state.as_ref()) {
        return cmd_update_txg(db_dir, check_only, with_geoip, manifest_override, jobs, force);
    }

    let mut state = match loaded_state {
        Some(s) => s,
        None => {
            let inferred = infer_local_pull_state(
                db_dir,
                manifest_override.unwrap_or(DEFAULT_MANIFEST_URL),
            )?;
            anyhow::ensure!(
                !inferred.shards.is_empty() || inferred.with_geoip || inferred.with_tz,
                "no shards or sidecars found in `{}` — run `texspace pull <preset> --out {}` first",
                db_dir.display(),
                db_dir.display()
            );
            inferred
        }
    };

    let manifest_url = manifest_override
        .map(str::to_string)
        .unwrap_or_else(|| {
            if state.manifest_url.is_empty() {
                DEFAULT_MANIFEST_URL.to_string()
            } else {
                state.manifest_url.clone()
            }
        });
    let (manifest, base_url) = fetch_pull_manifest(&manifest_url)?;

    let eff_buildings = state.with_buildings || with_buildings;
    let eff_parcels = state.with_parcels || with_parcels;
    let eff_geoip = state.with_geoip || with_geoip;
    let eff_tz = state.with_tz || with_tz;

    // Expand preset if recorded (automatically picks up newly added shards in `planet`/`eu`/etc.)
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(ref preset_name) = state.preset {
        if let Some(preset_sids) = manifest.presets.get(preset_name) {
            for sid in preset_sids {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        }
    }
    for sid in &state.shards {
        if manifest.shards.contains_key(sid) && seen.insert(sid.clone()) {
            selected.push(sid.clone());
        }
    }
    selected.sort();

    let (full_planet, to_download, up_to_date) = plan_incremental_updates(
        db_dir,
        &state,
        &selected,
        eff_buildings,
        eff_parcels,
        eff_geoip,
        eff_tz,
        &manifest,
        force,
    );

    let prev_release = if state.release.is_empty() {
        "untracked".to_string()
    } else {
        state.release.clone()
    };
    let dl_zst: u64 = to_download.iter().map(|p| p.art.compressed_bytes).sum();
    let dl_raw: u64 = to_download.iter().map(|p| p.art.raw_bytes).sum();

    println!(
        "texspace update: {} ({} -> {}) | {} to update ({:.2} GB download -> {:.2} GB), {} up-to-date",
        db_dir.display(),
        prev_release,
        manifest.release,
        to_download.len(),
        dl_zst as f64 / 1e9,
        dl_raw as f64 / 1e9,
        up_to_date.len()
    );

    if check_only {
        for p in &to_download {
            println!(
                "  [{:<13}] {:<28} ({:.1} MB zstd -> {:.1} MB)",
                p.reason,
                p.label,
                p.art.compressed_bytes as f64 / 1e6,
                p.art.raw_bytes as f64 / 1e6
            );
        }
        if to_download.is_empty() {
            println!("Already up-to-date!");
        }
        return Ok(());
    }

    if to_download.is_empty() {
        // Persist `.texspace-manifest.json` on legacy migration or release metadata refresh
        state.release = manifest.release.clone();
        state.manifest_url = manifest_url;
        state.shards = selected;
        state.with_buildings = eff_buildings;
        state.with_parcels = eff_parcels;
        state.with_geoip = eff_geoip;
        state.with_tz = eff_tz;
        for (rel_key, sha) in up_to_date {
            state.files.insert(rel_key, sha);
        }
        save_local_pull_state(db_dir, &state)?;
        println!("Already up-to-date ({:.2}s).", t0.elapsed().as_secs_f64());
        return Ok(());
    }

    ensure_zstd_available()?;

    let needs_router_rebuild = !full_planet
        && to_download
            .iter()
            .any(|p| p.rel_key.ends_with("/core.db") || p.rel_key.ends_with("/parcels.db"));

    state.manifest_url = manifest_url;
    state.shards = selected;
    state.with_buildings = eff_buildings;
    state.with_parcels = eff_parcels;
    state.with_geoip = eff_geoip;
    state.with_tz = eff_tz;
    for (rel_key, sha) in up_to_date {
        state.files.insert(rel_key, sha);
    }
    let state_lock = std::sync::Mutex::new(state);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_and_install_artifact(&base_url, &plan.label, &plan.dest, plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(db_dir, &st);
                }
                println!(
                    "  [updated:{:<7}] {:<28} ({:.1} MB -> {:.1} MB)",
                    plan.reason,
                    plan.label,
                    plan.art.compressed_bytes as f64 / 1e6,
                    plan.art.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let mut final_state = state_lock.into_inner().unwrap();
    let release_upgraded = !final_state.release.is_empty() && final_state.release != manifest.release;
    final_state.release = manifest.release.clone();
    save_local_pull_state(db_dir, &final_state)?;

    if needs_router_rebuild {
        rebuild_local_router_atomic(db_dir)?;
    }

    if prune_delta && (release_upgraded || prev_release == "untracked") {
        let delta_path = db_dir.join("osm_delta.db");
        if delta_path.exists() {
            std::fs::remove_file(&delta_path)?;
            println!("Pruned stale {} after snapshot upgrade.", delta_path.display());
        }
    }

    println!(
        "\nUpdated {} file(s) to {} in {:.1}s!",
        to_download.len(),
        manifest.release,
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}


pub(crate) fn verify_sha256(path: &std::path::Path, expected_hex: &str) -> Result<()> {
    if expected_hex.is_empty() {
        return Ok(());
    }
    let out = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .or_else(|_| std::process::Command::new("sha256sum").arg(path).output());
    if let Ok(o) = out {
        if o.status.success() {
            let text = String::from_utf8_lossy(&o.stdout);
            if let Some(actual) = text.split_whitespace().next() {
                anyhow::ensure!(
                    actual.eq_ignore_ascii_case(expected_hex),
                    "SHA-256 mismatch for {}: expected {}, got {}",
                    path.display(),
                    expected_hex,
                    actual
                );
            }
        }
    }
    Ok(())
}


#[cfg(test)]
mod pull_tests {
    use super::*;
    use texspace_index::{BuildConfig, IndexBuilder};

    #[test]
    fn incremental_update_plans_sha256_diff_atomic_swap_and_legacy_migration() {
        let base = std::env::temp_dir().join(format!(
            "texspace_update_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let mirror_v1 = base.join("mirror/v1");
        let mirror_v2 = base.join("mirror/v2");
        let out_dir = base.join("installed");
        std::fs::create_dir_all(mirror_v1.join("shards/a")).unwrap();
        std::fs::create_dir_all(mirror_v1.join("shards/b")).unwrap();
        std::fs::create_dir_all(mirror_v2.join("shards/a")).unwrap();
        std::fs::create_dir_all(mirror_v2.join("shards/b")).unwrap();

        // Build tiny valid SQLite shard DBs so `rebuild_local_router_atomic` also runs end-to-end!
        let make_zst = |raw_path: &std::path::Path, zst_path: &std::path::Path| -> (u64, u64, String) {
            let raw_bytes = std::fs::metadata(raw_path).unwrap().len();
            let st = std::process::Command::new("zstd")
                .args(["-3", "-f", "-q"])
                .arg(raw_path)
                .arg("-o")
                .arg(zst_path)
                .status()
                .unwrap();
            assert!(st.success());
            let comp_bytes = std::fs::metadata(zst_path).unwrap().len();
            // Compute SHA-256 via shasum/sha256sum helper matching verify_sha256
            let out = std::process::Command::new("shasum")
                .args(["-a", "256"])
                .arg(zst_path)
                .output()
                .or_else(|_| {
                    std::process::Command::new("sha256sum")
                        .arg(zst_path)
                        .output()
                })
                .unwrap();
            assert!(out.status.success());
            let sha = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            (raw_bytes, comp_bytes, sha)
        };

        let build_tiny_shard = |path: &std::path::Path, city: &str, lat: f64, lon: f64| {
            let b = IndexBuilder::new(BuildConfig::default());
            b.build(
                path,
                vec![texspace_ingest::RawEntity {
                    source: texspace_ingest::Source::Wof,
                    layer: texspace_ingest::Layer::Locality,
                    source_id: format!("wof:{city}"),
                    name: city.to_string(),
                    shortcode: String::new(),
                    lat,
                    lon,
                    popularity: 0.8,
                    attributes: vec![city.to_lowercase()],
                    parents: vec![],
                    geometry: geo::Geometry::Point(geo::Point::new(lon, lat)),
                    point_radius_m: 1000.0,
                }],
                vec![],
                vec![],
            )
            .unwrap();
        };

        let raw_a1 = base.join("raw_a1.db");
        let raw_b1 = base.join("raw_b1.db");
        let raw_b2 = base.join("raw_b2.db");
        build_tiny_shard(&raw_a1, "Alpha", 37.0, -122.0);
        build_tiny_shard(&raw_b1, "Beta", 40.0, -74.0);
        build_tiny_shard(&raw_b2, "BetaUpdated", 40.1, -74.1);

        let a1_zst = mirror_v1.join("shards/a/core.db.zst");
        let b1_zst = mirror_v1.join("shards/b/core.db.zst");
        let (a1_raw, a1_cmp, a1_sha) = make_zst(&raw_a1, &a1_zst);
        let (b1_raw, b1_cmp, b1_sha) = make_zst(&raw_b1, &b1_zst);

        // v2 keeps shard `a` identical and updates ONLY shard `b`
        let a2_zst = mirror_v2.join("shards/a/core.db.zst");
        std::fs::copy(&a1_zst, &a2_zst).unwrap();
        let b2_zst = mirror_v2.join("shards/b/core.db.zst");
        let (b2_raw, b2_cmp, b2_sha) = make_zst(&raw_b2, &b2_zst);
        assert_ne!(b1_sha, b2_sha);

        let m1_path = base.join("latest.json");
        let m1 = serde_json::json!({
            "release": "v2026.11",
            "mirrors": [format!("file://{}", mirror_v1.display())],
            "presets": {"ab": ["a", "b"]},
            "shards": {
                "a": {"core": {"path": "shards/a/core.db.zst", "raw_bytes": a1_raw, "compressed_bytes": a1_cmp, "sha256": a1_sha}},
                "b": {"core": {"path": "shards/b/core.db.zst", "raw_bytes": b1_raw, "compressed_bytes": b1_cmp, "sha256": b1_sha}},
            }
        });
        std::fs::write(&m1_path, serde_json::to_vec_pretty(&m1).unwrap()).unwrap();
        let m_url = format!("file://{}", m1_path.display());

        // 1. Initial pull writes shards + router.db + .texspace-manifest.json
        cmd_pull("ab", &out_dir, false, false, false, false, false, &m_url, 2, false).unwrap();
        let st1 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st1.release, "v2026.11");
        assert_eq!(st1.preset.as_deref(), Some("ab"));
        assert_eq!(st1.files.get("shards/a/core.db").map(String::as_str), Some(a1_sha.as_str()));
        assert_eq!(st1.files.get("shards/b/core.db").map(String::as_str), Some(b1_sha.as_str()));
        assert!(out_dir.join("router.db").exists());

        // 2. Publish v2026.12 where ONLY shard `b` changed
        let m2 = serde_json::json!({
            "release": "v2026.12",
            "mirrors": [format!("file://{}", mirror_v2.display())],
            "presets": {"ab": ["a", "b"]},
            "shards": {
                "a": {"core": {"path": "shards/a/core.db.zst", "raw_bytes": a1_raw, "compressed_bytes": a1_cmp, "sha256": a1_sha}},
                "b": {"core": {"path": "shards/b/core.db.zst", "raw_bytes": b2_raw, "compressed_bytes": b2_cmp, "sha256": b2_sha}},
            }
        });
        std::fs::write(&m1_path, serde_json::to_vec_pretty(&m2).unwrap()).unwrap();

        // Plant a dummy osm_delta.db to verify --prune-delta removes it on release upgrade
        let delta_file = out_dir.join("osm_delta.db");
        std::fs::write(&delta_file, b"stale").unwrap();

        // 3. Dry-run `--check` leaves disk & state untouched, plans ONLY shard `b`
        let (mf2, _) = fetch_pull_manifest(&m_url).unwrap();
        let (_, plan, kept) = plan_incremental_updates(
            &out_dir, &st1, &st1.shards, false, false, false, false, &mf2, false,
        );
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].rel_key, "shards/b/core.db");
        assert_eq!(plan[0].reason, "changed");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "shards/a/core.db");

        cmd_update(&out_dir, true, false, false, false, false, true, None, 2, false).unwrap();
        assert!(delta_file.exists(), "--check must not modify disk");
        assert_eq!(load_local_pull_state(&out_dir).unwrap().unwrap().release, "v2026.11");

        // 4. Real incremental update swaps ONLY shard `b`, keeps shard `a`, updates state & prunes delta!
        let a_mtime_before = std::fs::metadata(out_dir.join("shards/a/core.db")).unwrap().modified().unwrap();
        cmd_update(&out_dir, false, false, false, false, false, true, None, 2, false).unwrap();
        let a_mtime_after = std::fs::metadata(out_dir.join("shards/a/core.db")).unwrap().modified().unwrap();
        assert_eq!(a_mtime_before, a_mtime_after, "unchanged shard `a` must not be touched");
        assert!(!delta_file.exists(), "--prune-delta should clear stale osm_delta.db on release upgrade");
        let st2 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st2.release, "v2026.12");
        assert_eq!(st2.files.get("shards/b/core.db").map(String::as_str), Some(b2_sha.as_str()));

        // 5. Legacy directory migration (without `.texspace-manifest.json`) auto-infers installed shards
        std::fs::remove_file(out_dir.join(LOCAL_STATE_FILENAME)).unwrap();
        let inferred = infer_local_pull_state(&out_dir, &m_url).unwrap();
        assert_eq!(inferred.shards, vec!["a", "b"]);
        cmd_update(&out_dir, false, false, false, false, false, false, Some(&m_url), 2, false).unwrap();
        let st3 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st3.release, "v2026.12");
        assert_eq!(st3.files.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn txg_pull_single_shard_upgrade_to_multi_and_incremental_update() {
        let base = std::env::temp_dir().join(format!(
            "texspace_txg_pull_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let mirror = base.join("mirror");
        let out_dir = base.join("installed");
        std::fs::create_dir_all(mirror.join("shards")).unwrap();
        std::fs::create_dir_all(mirror.join("layers")).unwrap();

        let write_blob = |rel: &str, bytes: &[u8]| -> (u64, String) {
            let p = mirror.join(rel);
            std::fs::write(&p, bytes).unwrap();
            let out = std::process::Command::new("shasum")
                .args(["-a", "256"])
                .arg(&p)
                .output()
                .or_else(|_| std::process::Command::new("sha256sum").arg(&p).output())
                .unwrap();
            assert!(out.status.success());
            let sha = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            (bytes.len() as u64, sha)
        };

        let (r_len, r_sha) = write_blob("router.txg", b"TXGR-router-v1");
        let (ca_len, ca_sha) = write_blob("shards/us_ca.txg", b"TXGS-us_ca-v1");
        let (ny_len, ny_sha) = write_blob("shards/us_ny.txg", b"TXGS-us_ny-v1");
        let (tz_len, tz_sha) = write_blob("tz.txg", b"TXGT-tz-v1");

        let m_path = base.join("manifest.json");
        let make_manifest = |ca: (u64, &str), ny: (u64, &str)| {
            serde_json::json!({
                "format": "txg-v4",
                "prefix": "txg/v4",
                "base_url": format!("file://{}", mirror.display()),
                "router": { "path": "router.txg", "bytes": r_len, "sha256": r_sha },
                "shards": [
                    { "id": "us_ca", "path": "shards/us_ca.txg", "bytes": ca.0, "sha256": ca.1 },
                    { "id": "us_ny", "path": "shards/us_ny.txg", "bytes": ny.0, "sha256": ny.1 }
                ],
                "sidecars": [
                    { "path": "tz.txg", "bytes": tz_len, "sha256": tz_sha }
                ]
            })
        };
        std::fs::write(
            &m_path,
            serde_json::to_vec_pretty(&make_manifest((ca_len, &ca_sha), (ny_len, &ny_sha)))
                .unwrap(),
        )
        .unwrap();
        let m_url = format!("file://{}", m_path.display());

        // 1. Single-shard pull (`us_ca`): skips router.txg, pulls shards/us_ca.txg + tz.txg!
        cmd_pull_txg("us_ca", &out_dir, false, false, false, false, false, &m_url, 2, false)
            .unwrap();
        assert!(out_dir.join("shards/us_ca.txg").is_file());
        assert!(out_dir.join("tz.txg").is_file());
        assert!(
            !out_dir.join("router.txg").exists(),
            "single-shard TXG pull should skip 500MB router.txg"
        );
        let st1 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st1.format, "txg-v4");
        assert_eq!(st1.shards, vec!["us_ca"]);

        // 2. Adding a second shard (`us_ny`) automatically pulls router.txg as well!
        cmd_pull_txg("us_ny", &out_dir, false, false, false, false, false, &m_url, 2, false)
            .unwrap();
        assert!(out_dir.join("shards/us_ny.txg").is_file());
        assert!(out_dir.join("router.txg").is_file());
        let st2 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st2.shards, vec!["us_ca", "us_ny"]);

        // 3. Update ONLY `us_ny` upstream -> `cmd_update` detects TXG v4 and replaces ONLY us_ny!
        let (ny2_len, ny2_sha) = write_blob("shards/us_ny.txg", b"TXGS-us_ny-v2-updated");
        std::fs::write(
            &m_path,
            serde_json::to_vec_pretty(&make_manifest((ca_len, &ca_sha), (ny2_len, &ny2_sha)))
                .unwrap(),
        )
        .unwrap();
        let ca_mtime_before = std::fs::metadata(out_dir.join("shards/us_ca.txg"))
            .unwrap()
            .modified()
            .unwrap();
        cmd_update(&out_dir, false, false, false, false, false, false, None, 2, false).unwrap();
        let ca_mtime_after = std::fs::metadata(out_dir.join("shards/us_ca.txg"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(ca_mtime_before, ca_mtime_after, "unchanged TXG shard must not be re-downloaded");
        assert_eq!(
            std::fs::read(out_dir.join("shards/us_ny.txg")).unwrap(),
            b"TXGS-us_ny-v2-updated"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
