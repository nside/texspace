use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Geometry, Point};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_text::{is_junk_attribute, normalize_attribute};
use tracing::info;

use crate::{Layer, RawEntity, Source};

/// Strictly filtered GeoNames TSV reader:
/// - Skips `class=A` & `class=P` (admin boundaries & populated places owned by WOF).
/// - Skips noisy `class=S` rows except major landmark codes (`UNIV`, `AIRP`, `BDG`, `PIER`, `MNMT`, `STDM`, `MUS`).
/// - Keeps high-signal natural/park features (`T` peaks/valleys/beaches/islands, `H` bays/lakes/harbors, `L` parks).
pub fn read_geonames_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path).with_context(|| format!("opening GeoNames {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut entities = Vec::new();

    for line in reader.lines() {
        let line = line?;
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 15 {
            continue;
        }
        let gn_id = cols[0];
        let name = cols[1].trim();
        let ascii_name = cols[2].trim();
        let alt_names = cols[3];
        let lat: f64 = match cols[4].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[5].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !is_valid_lat_lon(lat, lon) || name.is_empty() {
            continue;
        }

        let fclass = cols[6];
        let fcode = cols[7];

        let keep = match fclass {
            "T" => matches!(
                fcode,
                "MT" | "PK" | "VLC" | "VAL" | "ISL" | "ISLS" | "BCH" | "CAPE" | "CONE" | "CNYN"
                    | "CRTR" | "MTS" | "PEN" | "PT"
            ),
            "H" => matches!(fcode, "BAY" | "LK" | "HBR" | "LGN" | "COVE" | "FLLS" | "STRT"),
            "L" => matches!(fcode, "PRK" | "RES" | "RESN" | "RESW" | "AMUS"),
            "S" => matches!(
                fcode,
                "UNIV" | "AIRP" | "BDG" | "PIER" | "MNMT" | "STDM" | "MUS" | "OBS" | "LTHSE"
            ),
            _ => false,
        };

        if !keep {
            continue;
        }

        let mut attr_set: HashSet<String> = HashSet::new();
        for cand in [name, ascii_name] {
            let norm = normalize_attribute(cand);
            if !is_junk_attribute(&norm) {
                attr_set.insert(norm);
            }
        }

        // Selectively include Latin/Hawaiian alternate names (skip Cyrillic/CJK/Arabic & long junk).
        for alt in alt_names.split(',') {
            let alt = alt.trim();
            if alt.len() < 3 || alt.len() > 40 || alt.split_whitespace().count() > 4 {
                continue;
            }
            if !alt.chars().all(|c| {
                c.is_ascii()
                    || matches!(
                        c,
                        'ʻ' | '‘' | '’' | 'ā' | 'ē' | 'ī' | 'ō' | 'ū' | 'Ā' | 'Ē' | 'Ī' | 'Ō' | 'Ū'
                            | 'á' | 'é' | 'í' | 'ó' | 'ú' | 'ñ' | 'ü'
                    )
            }) {
                continue;
            }
            let norm = normalize_attribute(alt);
            if !is_junk_attribute(&norm) {
                attr_set.insert(norm);
            }
        }

        if attr_set.is_empty() {
            continue;
        }

        let pop: f64 = cols[14].parse().unwrap_or(0.0);
        let popularity = if pop > 0.0 {
            ((pop + 1.0).ln() / 18.0).clamp(0.25, 0.90)
        } else if matches!(fcode, "AIRP" | "UNIV" | "VLC" | "VAL" | "PRK" | "BAY" | "HBR") {
            0.45
        } else {
            0.25
        };

        // Landmarks like mountains, valleys, bays, universities get a slightly larger cap radius
        // so queries combining them with nearby cities/ZIPs intersect cleanly.
        let radius_m = match fcode {
            "VAL" | "MT" | "VLC" | "ISL" | "MTS" | "BAY" | "LK" | "HBR" | "PRK" => 1_500.0,
            "AIRP" | "UNIV" | "BDG" | "CONE" | "CAPE" | "BCH" => 800.0,
            _ => 300.0,
        };

        let mut attributes: Vec<String> = attr_set.into_iter().collect();
        attributes.sort();

        entities.push(RawEntity {
            source: Source::Geonames,
            layer: Layer::Landmark,
            source_id: format!("gn:{gn_id}"),
            name: name.to_string(),
            shortcode: String::new(),
            lat,
            lon,
            popularity,
            attributes,
            parents: Vec::new(),
            geometry: Geometry::Point(Point::new(lon, lat)),
            point_radius_m: radius_m,
        });
    }

    info!(count = entities.len(), "ingested filtered GeoNames landmarks");
    Ok(entities)
}
