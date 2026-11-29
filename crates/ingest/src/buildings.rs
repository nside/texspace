use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use tracing::info;

/// Lightweight building rooftop record (centroid + approximate footprint area in m²)
/// ingested from Overture Maps `theme=buildings/type=building` TSV exports.
#[derive(Clone, Copy, Debug)]
pub struct RawBuilding {
    pub lat: f64,
    pub lon: f64,
    pub area_m2: f32,
}

/// Stream a `lat\tlon\tarea_m2` TSV file (with optional header row) into `Vec<RawBuilding>`.
pub fn read_buildings_tsv(path: &Path) -> Result<Vec<RawBuilding>> {
    let file =
        File::open(path).with_context(|| format!("opening buildings TSV {}", path.display()))?;
    let reader = BufReader::with_capacity(256 * 1024, file);
    let mut out = Vec::new();

    for (line_no, line) in reader.lines().enumerate() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        if line_no == 0 && (line.starts_with("lat") || line.starts_with("LAT")) {
            continue;
        }
        let mut parts = line.split('\t');
        let Some(lat_s) = parts.next() else { continue };
        let Some(lon_s) = parts.next() else { continue };
        let area_s = parts.next().unwrap_or("120.0");

        let Ok(lat) = lat_s.trim().parse::<f64>() else {
            continue;
        };
        let Ok(lon) = lon_s.trim().parse::<f64>() else {
            continue;
        };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            continue;
        }
        let area_m2 = area_s.trim().parse::<f32>().unwrap_or(120.0).max(1.0);
        out.push(RawBuilding { lat, lon, area_m2 });
    }

    info!(
        path = %path.display(),
        buildings = out.len(),
        "loaded building rooftop centroids"
    );
    Ok(out)
}
