use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{bail, Context, Result};
use geo::{Geometry, Point};
use texspace_text::normalize_attribute;

use crate::{Layer, RawEntity, Source};

/// Read a user-supplied CSV or TSV of private places/depots/warehouses/sites into `RawEntity`
/// records suitable for building a pluggable private overlay SQLite shard via `IndexBuilder`.
///
/// Recognized case-insensitive headers:
/// - Required: `name` (or `title`/`label`/`site_name`), `lat` (or `latitude`/`y`), `lon` (or `lng`/`longitude`/`x`)
/// - Optional: `id` (or `site_id`/`source_id`), `layer` (`venue`|`landmark`|`campus`|`street`|`neighbourhood`|`locality`),
///   `aliases` (or `alt_names`, separated by `|` or `;`), `city`/`locality`, `state`/`region`, `postcode`/`zip`, `popularity`
pub fn read_overlay_table(path: &Path) -> Result<Vec<RawEntity>> {
    let first_line = {
        let f = File::open(path)
            .with_context(|| format!("opening overlay input {}", path.display()))?;
        let mut br = BufReader::new(f);
        let mut s = String::new();
        br.read_line(&mut s)?;
        s
    };
    let delimiter = if first_line.contains('\t') { b'\t' } else { b',' };

    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .from_path(path)
        .with_context(|| format!("parsing overlay table {}", path.display()))?;

    let headers = rdr.headers()?.clone();
    let mut col_map: HashMap<String, usize> = HashMap::new();
    for (idx, h) in headers.iter().enumerate() {
        col_map.insert(h.trim().to_ascii_lowercase(), idx);
    }

    let find_col = |names: &[&str]| -> Option<usize> {
        names.iter().find_map(|&n| col_map.get(n).copied())
    };

    let Some(name_col) = find_col(&["name", "title", "label", "site_name"]) else {
        bail!("overlay input {} missing required 'name' column", path.display());
    };
    let Some(lat_col) = find_col(&["lat", "latitude", "y"]) else {
        bail!("overlay input {} missing required 'lat' column", path.display());
    };
    let Some(lon_col) = find_col(&["lon", "lng", "longitude", "x"]) else {
        bail!("overlay input {} missing required 'lon' column", path.display());
    };

    let id_col = find_col(&["id", "site_id", "source_id"]);
    let layer_col = find_col(&["layer", "type", "category"]);
    let alias_col = find_col(&["aliases", "alt_names", "alias"]);
    let city_col = find_col(&["locality", "city"]);
    let state_col = find_col(&["region", "state"]);
    let zip_col = find_col(&["postcode", "postalcode", "zip"]);
    let pop_col = find_col(&["popularity", "priority"]);

    let mut entities = Vec::new();
    for (row_idx, rec) in rdr.records().enumerate() {
        let rec = rec?;
        let name = rec.get(name_col).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        let Ok(lat) = rec.get(lat_col).unwrap_or("").trim().parse::<f64>() else {
            continue;
        };
        let Ok(lon) = rec.get(lon_col).unwrap_or("").trim().parse::<f64>() else {
            continue;
        };
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            continue;
        }

        let source_id = id_col
            .and_then(|c| rec.get(c))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("site_{}", row_idx + 1));

        let layer = layer_col
            .and_then(|c| rec.get(c))
            .map(|s| parse_overlay_layer(s.trim()))
            .unwrap_or(Layer::Venue);

        let popularity = pop_col
            .and_then(|c| rec.get(c))
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(0.82)
            .clamp(0.05, 1.0);

        let mut attrs: Vec<String> = Vec::new();
        let name_norm = normalize_attribute(name);
        if !name_norm.is_empty() {
            attrs.push(name_norm.clone());
        }
        if let Some(ac) = alias_col {
            if let Some(raw_aliases) = rec.get(ac) {
                for piece in raw_aliases.split(['|', ';']) {
                    let an = normalize_attribute(piece);
                    if !an.is_empty() && !attrs.contains(&an) {
                        attrs.push(an);
                    }
                }
            }
        }
        // Attach optional city/state/postcode as co-located attributes so queries like
        // `"Acme Depot 42 San Francisco"` or `"Acme Depot 42 94112"` resolve cleanly even
        // inside a standalone overlay shard without base WOF polygons!
        for opt_col in [city_col, state_col, zip_col].into_iter().flatten() {
            if let Some(val) = rec.get(opt_col) {
                let vn = normalize_attribute(val);
                if !vn.is_empty() && !attrs.contains(&vn) {
                    attrs.push(vn);
                }
            }
        }

        if attrs.is_empty() {
            continue;
        }

        entities.push(RawEntity {
            source: Source::Overlay,
            layer,
            source_id,
            name: name.to_string(),
            shortcode: String::new(),
            lat,
            lon,
            popularity,
            attributes: attrs,
            parents: Vec::new(),
            geometry: Geometry::Point(Point::new(lon, lat)),
            point_radius_m: layer.default_point_radius_m().max(250.0),
        });
    }

    Ok(entities)
}

fn parse_overlay_layer(raw: &str) -> Layer {
    match raw.to_ascii_lowercase().as_str() {
        "campus" | "facility" | "hub" | "warehouse" | "depot" => Layer::Campus,
        "landmark" | "site" => Layer::Landmark,
        "street" | "road" => Layer::Street,
        "neighbourhood" | "neighborhood" => Layer::Neighbourhood,
        "locality" | "city" => Layer::Locality,
        _ => Layer::Venue,
    }
}
