//! Live incremental OpenStreetMap `.osc` / `.osc.gz` replication sync for `texspace`.
//!
//! Fetches official OSM planet replication diffs (`minute`, `hour`, `day`) or regional Geofabrik
//! replication feeds, parses `.osc.gz` changefiles in pure Rust, and atomically swaps
//! `<db>/osm_delta.db` so running `texspace serve` instances hot-reload with zero downtime.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use texspace_engine::{OsmDeltaMetadata, OsmDeltaStore};
use texspace_ingest::{
    parse_osc_file, parse_replication_state_txt, resolve_replication_base_url, sequence_to_relpath,
    OsmReplicationState,
};
use tracing::{info, warn};

/// Resolve the target `osm_delta.db` path for a given `--db` directory or `.db` file.
pub fn resolve_delta_path(db: &Path, explicit_out: Option<&Path>) -> PathBuf {
    if let Some(out) = explicit_out {
        return out.to_path_buf();
    }
    if db.is_dir() {
        db.join("osm_delta.db")
    } else {
        db.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("osm_delta.db")
    }
}

/// Apply one or more local `.osc` or `.osc.gz` files atomically into `osm_delta.db`.
pub fn apply_local_osc_files(
    delta_path: &Path,
    files: &[PathBuf],
    bbox: Option<(f64, f64, f64, f64)>,
    sequence: Option<u64>,
) -> Result<OsmDeltaMetadata> {
    if files.is_empty() {
        bail!("at least one .osc or .osc.gz file is required");
    }
    let mut last_meta = OsmDeltaMetadata::default();
    for (idx, file) in files.iter().enumerate() {
        let t0 = Instant::now();
        let delta = parse_osc_file(file, bbox)?;
        let cp = sequence.map(|base| OsmReplicationState {
            sequence: base + idx as u64,
            timestamp: String::new(),
            source_url: "local".to_string(),
        });
        last_meta = OsmDeltaStore::apply_delta(delta_path, &delta, cp.as_ref())?;
        info!(
            file = %file.display(),
            upserted_entities = delta.stats.entities_upserted,
            upserted_addresses = delta.stats.addresses_upserted,
            tombstones = delta.stats.tombstones,
            total_entities = last_meta.entities,
            total_addresses = last_meta.addresses,
            elapsed_ms = format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
            "applied local OSM diff"
        );
    }
    Ok(last_meta)
}

fn curl_fetch_string(url: &str) -> Result<String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--retry-delay",
            "1",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
            "-A",
            concat!("texspace/", env!("CARGO_PKG_VERSION"), " (+https://texspace.dev)"),
            url,
        ])
        .output()
        .with_context(|| format!("spawning curl to fetch {url}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("HTTP fetch failed for {url}: {}", stderr.trim());
    }
    String::from_utf8(out.stdout).context("non-UTF-8 response from OSM replication state.txt")
}

fn curl_download_file(url: &str, dest: &Path) -> Result<()> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "3",
            "--retry-delay",
            "1",
            "--connect-timeout",
            "15",
            "--max-time",
            "120",
            "-A",
            concat!("texspace/", env!("CARGO_PKG_VERSION"), " (+https://texspace.dev)"),
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
        .with_context(|| format!("spawning curl to download {url}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("HTTP download failed for {url}: {}", stderr.trim());
    }
    Ok(())
}

/// Perform one replication catch-up pass (up to `max_steps` sequential `.osc.gz` diffs) against
/// an official OSM replication endpoint (`minute`, `hour`, `day`, or custom Geofabrik URL).
pub fn sync_osm_once(
    delta_path: &Path,
    source: &str,
    explicit_start_seq: Option<u64>,
    max_steps: usize,
    bbox: Option<(f64, f64, f64, f64)>,
) -> Result<(usize, OsmDeltaMetadata)> {
    let base_url = resolve_replication_base_url(source);
    let latest_txt = curl_fetch_string(&format!("{base_url}/state.txt"))?;
    let latest = parse_replication_state_txt(&latest_txt, &base_url)?;

    let existing = if delta_path.exists() {
        OsmDeltaStore::read_metadata(delta_path).ok()
    } else {
        None
    };

    // Determine starting sequence:
    //   1. Explicit `--sequence N` if provided;
    //   2. Stored `osm_delta.db` sequence + 1 if previously synced against the same stream;
    //   3. Otherwise start at `latest.sequence` (applies the newest diff cleanly without
    //      backfilling millions of historic diffs on first run).
    let start_seq = if let Some(s) = explicit_start_seq {
        s
    } else if let Some(prev) = existing
        .as_ref()
        .filter(|m| m.source_url.as_deref() == Some(base_url.as_str()))
        .and_then(|m| m.sequence)
    {
        prev + 1
    } else {
        latest.sequence
    };

    if start_seq > latest.sequence {
        let meta = existing.unwrap_or_else(|| OsmDeltaMetadata {
            path: delta_path.to_path_buf(),
            sequence: Some(latest.sequence),
            timestamp: Some(latest.timestamp.clone()),
            source_url: Some(base_url),
            ..OsmDeltaMetadata::default()
        });
        return Ok((0, meta));
    }

    let steps_cap = max_steps.max(1) as u64;
    let end_seq = latest.sequence.min(start_seq.saturating_add(steps_cap - 1));
    let mut applied = 0usize;
    let mut last_meta = existing.unwrap_or_default();

    let tmp_osc = delta_path.with_extension("osc.gz.tmp");
    for seq in start_seq..=end_seq {
        let rel = sequence_to_relpath(seq);
        let osc_url = format!("{base_url}/{rel}.osc.gz");
        let state_url = format!("{base_url}/{rel}.state.txt");
        let t0 = Instant::now();
        curl_download_file(&osc_url, &tmp_osc)?;
        let cp = curl_fetch_string(&state_url)
            .ok()
            .and_then(|txt| parse_replication_state_txt(&txt, &base_url).ok())
            .unwrap_or_else(|| OsmReplicationState {
                sequence: seq,
                timestamp: latest.timestamp.clone(),
                source_url: base_url.clone(),
            });
        let delta = parse_osc_file(&tmp_osc, bbox)?;
        let _ = std::fs::remove_file(&tmp_osc);
        last_meta = OsmDeltaStore::apply_delta(delta_path, &delta, Some(&cp))?;
        applied += 1;
        info!(
            sequence = seq,
            timestamp = %cp.timestamp,
            upserted_entities = delta.stats.entities_upserted,
            upserted_addresses = delta.stats.addresses_upserted,
            tombstones = delta.stats.tombstones,
            total_delta_entities = last_meta.entities,
            total_delta_addresses = last_meta.addresses,
            elapsed_ms = format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
            "synced OSM replication diff"
        );
    }
    let _ = std::fs::remove_file(&tmp_osc);

    Ok((applied, last_meta))
}

/// Default polling interval (seconds) for continuous `--watch` / `--osm-sync` mode.
pub fn default_sync_interval_secs(source: &str) -> u64 {
    match source.trim().to_ascii_lowercase().as_str() {
        "minute" | "minutely" => 60,
        "hour" | "hourly" => 600,
        "day" | "daily" => 3600,
        _ => 300,
    }
}

/// Spawn a background replication loop (used by `texspace serve --osm-sync`).
pub fn spawn_background_osm_sync(
    delta_path: PathBuf,
    source: String,
    interval_secs: u64,
    bbox: Option<(f64, f64, f64, f64)>,
) {
    tokio::spawn(async move {
        let sleep_dur = std::time::Duration::from_secs(interval_secs.max(15));
        info!(
            delta = %delta_path.display(),
            source = %source,
            interval_secs = sleep_dur.as_secs(),
            "background live OSM replication worker started"
        );
        loop {
            let dp = delta_path.clone();
            let src = source.clone();
            let res = tokio::task::spawn_blocking(move || sync_osm_once(&dp, &src, None, 5, bbox))
                .await;
            match res {
                Ok(Ok((n, meta))) if n > 0 => {
                    info!(
                        applied_steps = n,
                        sequence = ?meta.sequence,
                        entities = meta.entities,
                        addresses = meta.addresses,
                        tombstones = meta.tombstones,
                        "live OSM delta hot-reloaded"
                    );
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => warn!(error = %e, "background OSM sync tick failed; will retry"),
                Err(e) => warn!(error = %e, "background OSM sync task panicked; will retry"),
            }
            tokio::time::sleep(sleep_dur).await;
        }
    });
}
