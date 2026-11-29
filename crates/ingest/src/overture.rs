use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Geometry, Point};
use texspace_text::{is_bare_street_affix, is_junk_attribute, normalize_attribute};
use tracing::info;

use crate::model::{Layer, RawEntity, Source};

/// Stream high-confidence Overture Maps Places exported as TSV:
/// `id \t name \t category \t confidence \t lat \t lon`
///
/// Enforces strict TEXSPACE data hygiene: keeps high-value education, healthcare, civic,
/// transit, airport, park, landmark, museum, library, stadium, and major hotel/resort POIs
/// so global attributes stay compact and fast while dramatically boosting named-POI recall.
pub fn read_overture_places_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path)
        .with_context(|| format!("opening Overture places TSV {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if idx == 0 && line.starts_with("id\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 6 {
            continue;
        }
        let id = cols[0].trim();
        let name = cols[1].trim();
        let category = cols[2].trim();
        let conf: f64 = match cols[3].trim().parse() {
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
        if !lat.is_finite() || !lon.is_finite() || (lat.abs() < 0.01 && lon.abs() < 0.01) {
            continue;
        }

        let Some(layer) = keep_and_classify_overture_category(category, conf) else {
            continue;
        };

        let norm = normalize_attribute(name);
        if norm.len() < 4 || is_junk_attribute(&norm) || is_bare_street_affix(&norm) {
            continue;
        }
        if norm.chars().all(|c| c.is_ascii_digit() || c == ' ') {
            continue;
        }

        let mut attrs = vec![norm.clone()];
        // Index school/facility short aliases (`"parkview elementary school"` -> `"parkview elementary"`).
        for suffix in [
            " school",
            " hospital",
            " medical center",
            " health center",
            " airport",
            " international airport",
        ] {
            if let Some(stem) = norm.strip_suffix(suffix) {
                let stem = stem.trim();
                if stem.len() >= 6 && stem.contains(' ') && !is_junk_attribute(stem) {
                    attrs.push(stem.to_string());
                }
            }
        }
        attrs.sort();
        attrs.dedup();

        // Popularity prior derived from Overture confidence + category prominence.
        let cat_boost = match layer {
            Layer::Campus => 0.25,
            Layer::Landmark => 0.15,
            _ => 0.0,
        };
        let popularity = (conf * 0.55 + cat_boost).clamp(0.15, 0.85);

        out.push(RawEntity {
            source: Source::Overture,
            layer,
            source_id: format!("ov:{id}"),
            name: name.to_string(),
            shortcode: String::new(),
            attributes: attrs,
            lat,
            lon,
            popularity,
            parents: Vec::new(),
            geometry: Geometry::Point(Point::new(lon, lat)),
            point_radius_m: layer.default_point_radius_m(),
        });
    }

    info!(count = out.len(), path = %path.display(), "ingested filtered Overture Maps places");
    Ok(out)
}

fn keep_and_classify_overture_category(cat: &str, conf: f64) -> Option<Layer> {
    let c = cat.to_ascii_lowercase();
    // Skip high-cardinality small-business noise categories
    if c.contains("dental")
        || c.contains("medical_spa")
        || c.contains("gas_station")
        || c.contains("atm")
        || c.contains("parking")
        || c.contains("storage")
        || c.contains("salon")
        || c.contains("beauty")
    {
        return None;
    }
    if c.contains("university") || c.contains("college") || c.contains("airport") {
        return Some(Layer::Campus);
    }
    if c.contains("school")
        || c.contains("academy")
        || c.contains("hospital")
        || c.contains("medical_center")
        || c.contains("assisted_living")
        || c.contains("retirement")
        || c.contains("nursing")
        || c.contains("senior_care")
        || c.contains("rehabilitation")
        || c.contains("park")
        || c.contains("museum")
        || c.contains("library")
        || c.contains("landmark")
        || c.contains("monument")
        || c.contains("beach")
        || c.contains("stadium")
        || c.contains("arena")
        || c.contains("convention")
        || c.contains("government")
        || c.contains("city_hall")
        || c.contains("courthouse")
        || c.contains("fire_station")
        || c.contains("police")
        || c.contains("post_office")
        || c.contains("train_station")
        || c.contains("subway")
        || c.contains("ferry")
    {
        return Some(Layer::Landmark);
    }
    // Keep clinics, healthcare facilities, and community centers down to conf >= 0.55
    if conf >= 0.55
        && (c.contains("clinic")
            || c.contains("health_care")
            || c.contains("healthcare")
            || c.contains("urgent_care")
            || c.contains("adult_care")
            || c.contains("home_health")
            || c.contains("residential_care")
            || c.contains("community_center"))
    {
        return Some(Layer::Venue);
    }
    // Keep high-confidence hotels, resorts, shopping malls, theaters, cafes, pharmacies, groceries
    if conf >= 0.85
        && (c.contains("hotel")
            || c.contains("resort")
            || c.contains("shopping_center")
            || c.contains("mall")
            || c.contains("theater")
            || c.contains("theatre")
            || c.contains("zoo")
            || c.contains("aquarium")
            || c.contains("botanical")
            || c.contains("coffee")
            || c.contains("cafe")
            || c.contains("pharmacy")
            || c.contains("supermarket"))
    {
        return Some(Layer::Venue);
    }
    None
}
