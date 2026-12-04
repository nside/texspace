//! Wikidata CC0 geolocated landmark, civic POI, global prominence, and multilingual alias ingest.
//!
//! Reads compact TSV exported by `scripts/enrich_wikidata.py`:
//! `qid \t name \t layer \t sitelinks \t lat \t lon \t alt_names`
//!
//! Uses `Source::Geonames` (canonical authoritative landmark source) with `source_id = "wd:<qid>"`
//! so Wikidata landmarks outrank duplicate commercial Overture POIs while never shadowing exact-name
//! administrative cities/regions, and remain 100% idempotent across repeated `enrich-planet` runs.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Geometry, Point};
use texspace_text::{is_bare_street_affix, is_junk_attribute, normalize_attribute};
use tracing::info;

use crate::model::{Layer, RawEntity, Source};

fn parse_wikidata_layer(raw: &str) -> Option<Layer> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "campus" => Some(Layer::Campus),
        "landmark" => Some(Layer::Landmark),
        "venue" => Some(Layer::Venue),
        "neighbourhood" | "neighborhood" => Some(Layer::Neighbourhood),
        "locality" => Some(Layer::Locality),
        _ => None,
    }
}

fn is_disallowed_wikidata_name(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("(disambiguation)")
        || lower.starts_with("list of ")
        || lower.starts_with("category:")
        || lower.starts_with("template:")
        || lower.starts_with("wikipedia:")
        || lower.contains("wikimedia")
}

fn is_noisy_wikidata_alias(raw: &str) -> bool {
    // Reject Wikipedia disambiguators (`City Hall (London)`), comma-qualified strings
    // (`New York City, New York, USA`), bibliographic prefixes (`France. Musee...`),
    // and poetic/ambiguous nicknames (`Capital of the World`, `City of Light`).
    if raw.contains(',') || raw.contains('(') || raw.contains(')') || raw.contains('.') {
        return true;
    }
    let lower = raw.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "capital of the world"
            | "the capital of the world"
            | "city of light"
            | "city of love"
            | "city of marble"
            | "city of seven hills"
            | "eternal city"
            | "the eternal city"
            | "the city of marble"
            | "big smoke"
            | "center of the universe"
            | "empire city"
            | "garden city"
            | "lion city"
            | "sin city"
            | "windy city"
            | "city hall"
            | "town hall"
            | "central station"
            | "main station"
            | "old town"
    )
}

/// Convert Wikipedia sitelink count (and optional `P1082` city population) into a calibrated
/// `[0.45, 0.97]` global prominence score.
pub fn wikidata_sitelinks_popularity(sitelinks: u32, layer: Layer) -> f64 {
    wikidata_fused_popularity(sitelinks, 0, layer)
}

pub fn wikidata_fused_popularity(sitelinks: u32, population: u64, layer: Layer) -> f64 {
    let sl_score = 0.38 + ((sitelinks as f64) + 1.0).ln() * 0.115;
    let base = if layer == Layer::Locality && population > 0 {
        let pop_score = (((population as f64) + 1.0).ln() / 17.5).clamp(0.40, 0.94);
        0.48 * pop_score + 0.52 * sl_score.clamp(0.40, 0.97)
    } else {
        sl_score
    };
    let cap = match layer {
        Layer::Venue => 0.84,
        Layer::Campus => 0.95,
        Layer::Landmark => 0.96,
        Layer::Neighbourhood => 0.92,
        Layer::Locality => 0.97,
        _ => 0.90,
    };
    base.clamp(0.45, cap)
}

/// Stream a Wikidata CC0 landmark/prominence TSV (`qid\tname\tlayer\tsitelinks\tlat\tlon\talt_names`).
pub fn read_wikidata_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path)
        .with_context(|| format!("opening Wikidata TSV {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if idx == 0 && line.starts_with("qid\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 6 {
            continue;
        }
        let qid = cols[0].trim();
        let name = cols[1].trim();
        let Some(layer) = parse_wikidata_layer(cols[2]) else {
            continue;
        };
        let sitelinks: u32 = match cols[3].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lat: f64 = match cols[4].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[5].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if qid.is_empty()
            || !lat.is_finite()
            || !lon.is_finite()
            || lat.abs() > 90.0
            || lon.abs() > 180.0
            || (lat.abs() < 0.01 && lon.abs() < 0.01)
            || is_disallowed_wikidata_name(name)
        {
            continue;
        }

        let norm = normalize_attribute(name);
        if norm.chars().count() < 2
            || (norm.is_ascii() && norm.len() < 3)
            || norm.chars().all(|c| c.is_ascii_digit() || c == ' ')
            || is_junk_attribute(&norm)
            || is_bare_street_affix(&norm)
        {
            continue;
        }

        let mut attrs = vec![norm.clone()];
        if let Some(alt_raw) = cols.get(6) {
            for piece in alt_raw.split('|') {
                let piece = piece.trim();
                if piece.is_empty()
                    || piece.len() > 64
                    || is_disallowed_wikidata_name(piece)
                    || is_noisy_wikidata_alias(piece)
                {
                    continue;
                }
                let an = normalize_attribute(piece);
                let is_iata_code = matches!(layer, Layer::Landmark | Layer::Campus)
                    && piece.len() == 3
                    && piece.bytes().all(|b| b.is_ascii_uppercase());
                let min_ascii = if is_iata_code
                    || (matches!(layer, Layer::Locality | Layer::Campus | Layer::Landmark)
                        && sitelinks >= 25)
                {
                    3
                } else {
                    4
                };
                if an.chars().count() >= 2
                    && (!an.is_ascii() || an.len() >= min_ascii)
                    && !an.chars().all(|c| c.is_ascii_digit() || c == ' ')
                    && !is_junk_attribute(&an)
                    && !is_bare_street_affix(&an)
                {
                    attrs.push(an);
                }
            }
        }
        attrs.sort();
        attrs.dedup();
        if attrs.len() > 40 {
            attrs.truncate(40);
        }

        let population: u64 = cols
            .get(7)
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        let popularity = wikidata_fused_popularity(sitelinks, population, layer);
        let point_radius_m = match layer {
            Layer::Locality => {
                if sitelinks >= 80 {
                    16_000.0
                } else {
                    8_000.0
                }
            }
            Layer::Neighbourhood => 2_500.0,
            _ => layer.default_point_radius_m(),
        };

        out.push(RawEntity {
            source: Source::Geonames,
            layer,
            source_id: format!("wd:{qid}"),
            name: name.to_string(),
            shortcode: String::new(),
            attributes: attrs,
            lat,
            lon,
            popularity,
            parents: Vec::new(),
            geometry: Geometry::Point(Point::new(lon, lat)),
            point_radius_m,
        });
    }

    info!(count = out.len(), path = %path.display(), "ingested Wikidata CC0 landmarks & aliases");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sitelinks_popularity_monotonic_and_bounded() {
        let low = wikidata_sitelinks_popularity(2, Layer::Landmark);
        let mid = wikidata_sitelinks_popularity(25, Layer::Landmark);
        let high = wikidata_sitelinks_popularity(180, Layer::Landmark);
        assert!(low >= 0.45 && low < mid && mid < high && high <= 0.96);
    }
}
