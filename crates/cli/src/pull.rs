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
const LOCAL_STATE_FILENAME: &str = ".texspace-manifest.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LocalPullState {
    schema_version: u32,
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
    /// Relative artifact key (e.g. `"router.db"`, `"geoip.db"`, `"shards/us_ca/core.db"`)
    /// -> verified remote compressed `.zst` SHA-256 hex digest.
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

fn fetch_pull_manifest(manifest_url: &str) -> Result<(PullManifest, String)> {
    let raw = if let Some(local) = manifest_url.strip_prefix("file://") {
        std::fs::read(local).with_context(|| format!("reading local manifest {local}"))?
    } else if !manifest_url.starts_with("http://") && !manifest_url.starts_with("https://") {
        std::fs::read(manifest_url)
            .with_context(|| format!("reading local manifest {manifest_url}"))?
    } else {
        let manifest_out = std::process::Command::new("curl")
            .args(["-fsSL", manifest_url])
            .output()
            .context("failed to run `curl` (install curl to use `texspace pull` / `update`)")?;
        anyhow::ensure!(
            manifest_out.status.success(),
            "failed to fetch manifest {}: {}",
            manifest_url,
            String::from_utf8_lossy(&manifest_out.stderr).trim()
        );
        manifest_out.stdout
    };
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

    let mut state = match load_local_pull_state(db_dir)? {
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
}
