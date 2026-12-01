//! Smart mobile offline pack selector and downloader (`texspace pull-mobile`).

use std::time::Instant;

use anyhow::{bail, Context, Result};
use rayon::prelude::*;

use crate::pull::verify_sha256;

#[derive(Clone, serde::Deserialize)]
struct MobilePackEntry {
    id: String,
    name: String,
    kind: String,
    path: String,
    entities: u64,
    addresses: u64,
    raw_bytes: u64,
    compressed_bytes: u64,
    sha256: String,
    #[serde(default)]
    bbox: Vec<f64>,
}

impl MobilePackEntry {
    fn is_world_base(&self) -> bool {
        self.kind == "mobile_world_base" || self.id == "world_base"
    }

    fn contains(&self, lat: f64, lon: f64) -> bool {
        self.bbox.len() == 4
            && lat >= self.bbox[0]
            && lat <= self.bbox[2]
            && lon >= self.bbox[1]
            && lon <= self.bbox[3]
    }

    fn bbox_area_deg2(&self) -> f64 {
        if self.bbox.len() != 4 {
            return f64::INFINITY;
        }
        (self.bbox[2] - self.bbox[0]).max(0.0) * (self.bbox[3] - self.bbox[1]).max(0.0)
    }

    fn distance_km(&self, lat: f64, lon: f64) -> f64 {
        if self.bbox.len() != 4 {
            return f64::INFINITY;
        }
        if self.contains(lat, lon) {
            return 0.0;
        }
        let clat = lat.clamp(self.bbox[0], self.bbox[2]);
        let clon = lon.clamp(self.bbox[1], self.bbox[3]);
        texspace_spatial::haversine_meters(lat, lon, clat, clon) / 1000.0
    }
}

#[derive(serde::Deserialize)]
struct MobileManifest {
    release: String,
    base_url: String,
    packs: Vec<MobilePackEntry>,
}

pub(crate) fn parse_lat_lon_arg(raw: &str) -> Result<(f64, f64)> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("invalid --near coordinate `{raw}`: expected `lat,lon`"))?;
    anyhow::ensure!(
        parts.len() == 2 && (-90.0..=90.0).contains(&parts[0]) && (-180.0..=180.0).contains(&parts[1]),
        "invalid --near coordinate `{raw}`: expected valid WGS84 `lat,lon`"
    );
    Ok((parts[0], parts[1]))
}

struct SmartMobileSelection<'a> {
    selected: Vec<&'a MobilePackEntry>,
    matched_metro: Option<&'a MobilePackEntry>,
    nearest_metro: Option<(&'a MobilePackEntry, f64)>,
}

fn select_smart_mobile_packs<'a>(
    packs: &'a [MobilePackEntry],
    lat: f64,
    lon: f64,
    compact_geo: bool,
    include_world_base: bool,
    border_margin_km: f64,
) -> SmartMobileSelection<'a> {
    let metros: Vec<&MobilePackEntry> = packs.iter().filter(|p| !p.is_world_base()).collect();
    let world_base = packs.iter().find(|p| p.is_world_base());

    let containing: Vec<&MobilePackEntry> = metros
        .iter()
        .copied()
        .filter(|p| p.contains(lat, lon))
        .collect();

    let (matched_metro, nearest_metro) = if !containing.is_empty() {
        let best = if compact_geo {
            containing
                .into_iter()
                .min_by_key(|p| p.compressed_bytes)
        } else {
            containing.into_iter().max_by(|a, b| {
                a.bbox_area_deg2()
                    .partial_cmp(&b.bbox_area_deg2())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        };
        (best, best.map(|b| (b, 0.0)))
    } else {
        let closest = metros
            .into_iter()
            .map(|p| (p, p.distance_km(lat, lon)))
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let matched = closest.and_then(|(p, d)| (d <= border_margin_km).then_some(p));
        (matched, closest)
    };

    let mut selected = Vec::new();
    if let Some(m) = matched_metro {
        selected.push(m);
    }
    if let Some(wb) = world_base {
        if include_world_base || matched_metro.is_none() {
            selected.push(wb);
        }
    }

    SmartMobileSelection {
        selected,
        matched_metro,
        nearest_metro,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_pull_mobile(
    target: &str,
    out_dir: &std::path::Path,
    near: Option<(f64, f64)>,
    compact_geo: bool,
    no_world_base: bool,
    dry_run: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let manifest_out = std::process::Command::new("curl")
        .args(["-fsSL", manifest_url])
        .output()
        .context("failed to run `curl` (install curl to use `texspace pull --mobile`)")?;
    anyhow::ensure!(
        manifest_out.status.success(),
        "failed to fetch mobile manifest {}: {}",
        manifest_url,
        String::from_utf8_lossy(&manifest_out.stderr).trim()
    );
    let manifest: MobileManifest = serde_json::from_slice(&manifest_out.stdout)
        .context("parsing remote mobile manifest.json")?;
    let base_url = manifest.base_url.trim_end_matches('/');

    if list_only {
        println!(
            "texspace mobile packs release {} ({} packs available)\nCatalog: {}\n",
            manifest.release,
            manifest.packs.len(),
            base_url
        );
        println!(
            "{:<14} {:>9} {:>9} {:>10} {:>10}  Region",
            "Pack ID", "zstd MB", "Raw MB", "Entities", "Rooftops"
        );
        println!("{}", "-".repeat(86));
        for p in &manifest.packs {
            println!(
                "{:<14} {:>9.1} {:>9.1} {:>10} {:>10}  {}",
                p.id,
                p.compressed_bytes as f64 / 1e6,
                p.raw_bytes as f64 / 1e6,
                p.entities,
                p.addresses,
                p.name
            );
        }
        return Ok(());
    }

    let selected: Vec<&MobilePackEntry> = if let Some((lat, lon)) = near {
        let plan = select_smart_mobile_packs(
            &manifest.packs,
            lat,
            lon,
            compact_geo,
            !no_world_base,
            25.0,
        );
        match plan.matched_metro {
            Some(m) => {
                println!(
                    "Smart geo match for ({:.4}, {:.4}): {} (`{}`, {:.1} MB zstd, strategy={})",
                    lat,
                    lon,
                    m.name,
                    m.id,
                    m.compressed_bytes as f64 / 1e6,
                    if compact_geo { "compact" } else { "metro" }
                );
            }
            None => {
                if let Some((nearest, dist_km)) = plan.nearest_metro {
                    println!(
                        "No pre-built metro pack covers ({:.4}, {:.4}) [nearest: `{}` at {:.0} km]. Falling back to `world_base`.",
                        lat, lon, nearest.id, dist_km
                    );
                } else {
                    println!(
                        "No pre-built metro pack covers ({:.4}, {:.4}). Falling back to `world_base`.",
                        lat, lon
                    );
                }
                println!(
                    "Tip: cut a custom rooftop pack for this area anytime with:\n  texspace pack-mobile metro --from data/global --id custom --bbox={:.3},{:.3},{:.3},{:.3} -o custom.db",
                    lat - 0.30,
                    lon - 0.35,
                    lat + 0.30,
                    lon + 0.35
                );
            }
        }
        plan.selected
    } else {
        let by_id: std::collections::HashMap<&str, &MobilePackEntry> =
            manifest.packs.iter().map(|p| (p.id.as_str(), p)).collect();
        let mut out: Vec<&MobilePackEntry> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for piece in target.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if piece.eq_ignore_ascii_case("all") {
                for p in &manifest.packs {
                    if seen.insert(p.id.as_str()) {
                        out.push(p);
                    }
                }
            } else if let Some(&p) = by_id.get(piece) {
                if seen.insert(p.id.as_str()) {
                    out.push(p);
                }
            } else {
                bail!(
                    "unknown mobile pack `{piece}` — run `texspace pull --mobile --list` to inspect available packs"
                );
            }
        }
        out
    };
    anyhow::ensure!(!selected.is_empty(), "no mobile packs selected");

    if dry_run {
        let total_zst: u64 = selected.iter().map(|p| p.compressed_bytes).sum();
        let total_raw: u64 = selected.iter().map(|p| p.raw_bytes).sum();
        println!(
            "Dry run [{}] ({} pack(s), {:.1} MB download -> {:.1} MB on disk):",
            manifest.release,
            selected.len(),
            total_zst as f64 / 1e6,
            total_raw as f64 / 1e6
        );
        for p in &selected {
            println!(
                "  - {:<14} {:>5.1} MB zst -> {:>5.1} MB raw  ({})",
                p.id,
                p.compressed_bytes as f64 / 1e6,
                p.raw_bytes as f64 / 1e6,
                p.name
            );
        }
        return Ok(());
    }

    let zstd_ok = std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        zstd_ok,
        "`zstd` binary not found in PATH (install via `brew install zstd` or `apt install zstd`)"
    );

    let total_zst: u64 = selected.iter().map(|p| p.compressed_bytes).sum();
    let total_raw: u64 = selected.iter().map(|p| p.raw_bytes).sum();
    println!(
        "Pulling {} texspace mobile pack(s) [{}] ({:.1} MB download -> {:.1} MB on disk) -> {}",
        selected.len(),
        manifest.release,
        total_zst as f64 / 1e6,
        total_raw as f64 / 1e6,
        out_dir.display()
    );
    std::fs::create_dir_all(out_dir)?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        selected
            .par_iter()
            .map(|p| {
                let dest = out_dir.join(format!("{}.db", p.id));
                if !force
                    && dest.exists()
                    && dest.metadata().map(|m| m.len()).unwrap_or(0) == p.raw_bytes
                {
                    println!("  [cached] {}.db ({})", p.id, p.kind);
                    return Ok(());
                }
                let url = format!("{base_url}/{}", p.path);
                let tmp_zst = dest.with_extension("db.zst.part");
                let tmp_db = dest.with_extension("db.part");
                let st = std::process::Command::new("curl")
                    .args(["-fsSL", "--retry", "3", "-o"])
                    .arg(&tmp_zst)
                    .arg(&url)
                    .status()
                    .with_context(|| format!("downloading {url}"))?;
                anyhow::ensure!(st.success(), "curl failed for {url}");

                verify_sha256(&tmp_zst, &p.sha256)?;

                let st_dec = std::process::Command::new("zstd")
                    .args(["-d", "-f", "-q"])
                    .arg(&tmp_zst)
                    .arg("-o")
                    .arg(&tmp_db)
                    .status()
                    .context("running zstd decompress")?;
                let _ = std::fs::remove_file(&tmp_zst);
                anyhow::ensure!(
                    st_dec.success(),
                    "zstd decompression failed for {}",
                    p.id
                );
                std::fs::rename(&tmp_db, &dest)?;
                println!(
                    "  [ok] {:<16} ({:.1} MB -> {:.1} MB)",
                    format!("{}.db", p.id),
                    p.compressed_bytes as f64 / 1e6,
                    p.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    println!(
        "\nReady in {:.1}s! Multi-pack engine auto-mounts every *.db in {}:\n  texspace query --db {} \"4865 Mission St, San Francisco\"",
        t0.elapsed().as_secs_f64(),
        out_dir.display(),
        out_dir.display()
    );
    Ok(())
}


#[cfg(test)]
mod smart_mobile_tests {
    use super::*;

    fn sample_catalog() -> Vec<MobilePackEntry> {
        vec![
            MobilePackEntry {
                id: "world_base".into(),
                name: "Global Base".into(),
                kind: "mobile_world_base".into(),
                path: "world_base.db.zst".into(),
                entities: 108_898,
                addresses: 0,
                raw_bytes: 91_700_000,
                compressed_bytes: 31_700_000,
                sha256: "aaa".into(),
                bbox: vec![-90.0, -180.0, 90.0, 180.0],
            },
            MobilePackEntry {
                id: "sf_bay".into(),
                name: "SF Bay Area".into(),
                kind: "mobile_metro".into(),
                path: "sf_bay.db.zst".into(),
                entities: 119_367,
                addresses: 775_648,
                raw_bytes: 86_800_000,
                compressed_bytes: 27_700_000,
                sha256: "bbb".into(),
                bbox: vec![37.20, -122.60, 38.05, -121.70],
            },
            MobilePackEntry {
                id: "sf_city".into(),
                name: "SF City".into(),
                kind: "mobile_metro".into(),
                path: "sf_city.db.zst".into(),
                entities: 11_040,
                addresses: 244_989,
                raw_bytes: 16_000_000,
                compressed_bytes: 5_200_000,
                sha256: "ccc".into(),
                bbox: vec![37.68, -122.53, 37.84, -122.34],
            },
            MobilePackEntry {
                id: "london".into(),
                name: "Greater London".into(),
                kind: "mobile_metro".into(),
                path: "london.db.zst".into(),
                entities: 333_484,
                addresses: 288_708,
                raw_bytes: 189_800_000,
                compressed_bytes: 43_600_000,
                sha256: "ddd".into(),
                bbox: vec![51.28, -0.52, 51.70, 0.34],
            },
        ]
    }

    #[test]
    fn smart_geo_selects_metro_vs_compact_border_and_fallback() {
        let packs = sample_catalog();

        let p_metro = select_smart_mobile_packs(&packs, 37.7749, -122.4194, false, true, 25.0);
        assert_eq!(p_metro.matched_metro.unwrap().id, "sf_bay");
        let ids: Vec<&str> = p_metro.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["sf_bay", "world_base"]);

        let p_compact = select_smart_mobile_packs(&packs, 37.7749, -122.4194, true, false, 25.0);
        assert_eq!(p_compact.matched_metro.unwrap().id, "sf_city");
        let ids_c: Vec<&str> = p_compact.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids_c, vec!["sf_city"]);

        let p_border = select_smart_mobile_packs(&packs, 38.15, -122.25, false, true, 25.0);
        assert_eq!(p_border.matched_metro.unwrap().id, "sf_bay");

        let p_denver = select_smart_mobile_packs(&packs, 39.7392, -104.9903, false, false, 25.0);
        assert!(p_denver.matched_metro.is_none());
        let ids_d: Vec<&str> = p_denver.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids_d, vec!["world_base"]);
        assert_eq!(p_denver.nearest_metro.unwrap().0.id, "sf_bay");
    }

}
