use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Centroid, Geometry};
use geojson::GeoJson;
use serde_json::Value;
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_spatial::parse_wkt_polygon;
use texspace_text::{is_junk_attribute, normalize_attribute, normalize_housenumber};
use tracing::info;

use crate::RawParcel;

/// Normalize an Assessor's Parcel Number (APN) or Hawaii Tax Map Key (TMK) into a lowercase
/// alphanumeric key (`"7261-001"` -> `"7261001"`, `"1-2-1-010:042"` -> `"121010042"`).
pub fn normalize_apn(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Read parcel polygons from a `.csv` (WKT) or `.geojson` file, or all `.csv`/`.geojson` files in a directory.
pub fn read_parcels_path(path: &Path) -> Result<Vec<RawParcel>> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
    } else if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let p = entry?.path();
            if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("csv" | "geojson" | "json")
            ) {
                files.push(p);
            }
        }
        files.sort();
    }

    let mut parcels = Vec::new();
    for file in files {
        match file.extension().and_then(|e| e.to_str()) {
            Some("csv") => read_parcels_csv(&file, &mut parcels)?,
            Some("geojson") => read_parcels_geojson(&file, &mut parcels)?,
            _ => {}
        }
    }

    info!(count = parcels.len(), "ingested parcel polygons");
    Ok(parcels)
}

fn read_parcels_csv(path: &Path, out: &mut Vec<RawParcel>) -> Result<()> {
    let mut rdr = csv::ReaderBuilder::new()
        .flexible(true)
        .from_path(path)
        .with_context(|| format!("opening parcels CSV {}", path.display()))?;
    let headers = rdr.headers()?.clone();
    let col = |names: &[&str]| -> Option<usize> {
        headers
            .iter()
            .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
    };

    let i_blklot = col(&["blklot", "mapblklot", "apn", "parcel_id", "tmk9txt", "tmk"]);
    let i_block = col(&["block_num"]);
    let i_lot = col(&["lot_num"]);
    let i_active = col(&["active"]);
    let i_from = col(&["from_address_num", "number", "housenumber"]);
    let i_to = col(&["to_address_num"]);
    let i_st_name = col(&["street_name", "street"]);
    let i_st_type = col(&["street_type"]);
    let i_shape = col(&["shape", "wkt", "geometry", "the_geom"]);
    let i_lat = col(&["centroid_latitude", "lat", "latitude"]);
    let i_lon = col(&["centroid_longitude", "lon", "longitude"]);
    let i_pc = col(&["zip_code", "zipcode", "postcode"]);

    let Some(i_shape) = i_shape else {
        return Ok(());
    };

    let mut count = 0usize;
    for rec in rdr.records() {
        let Ok(rec) = rec else {
            continue;
        };

        // Skip retired/inactive parcels (e.g. DataSF "Active and Retired" includes retired history).
        if let Some(ia) = i_active {
            let act = rec.get(ia).unwrap_or("").trim();
            if act.eq_ignore_ascii_case("false") || act == "0" {
                continue;
            }
        }

        let raw_apn = i_blklot
            .and_then(|i| rec.get(i))
            .unwrap_or("")
            .trim();
        let apn_norm = normalize_apn(raw_apn);
        if apn_norm.is_empty() {
            continue;
        }
        let apn_display = match (
            i_block.and_then(|i| rec.get(i)).map(str::trim).filter(|s| !s.is_empty()),
            i_lot.and_then(|i| rec.get(i)).map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(b), Some(l)) => format!("{b}-{l}"),
            _ => raw_apn.to_string(),
        };

        let wkt = rec.get(i_shape).unwrap_or("").trim();
        let Some(geometry) = parse_wkt_polygon(wkt) else {
            continue;
        };

        let lat_opt = i_lat.and_then(|i| rec.get(i)).and_then(|s| s.trim().parse::<f64>().ok());
        let lon_opt = i_lon.and_then(|i| rec.get(i)).and_then(|s| s.trim().parse::<f64>().ok());
        let (lat, lon) = match (lat_opt, lon_opt) {
            (Some(la), Some(lo)) if is_valid_lat_lon(la, lo) => (la, lo),
            _ => match geometry.centroid() {
                Some(c) if is_valid_lat_lon(c.y(), c.x()) => (c.y(), c.x()),
                _ => continue,
            },
        };

        let st_name = i_st_name.and_then(|i| rec.get(i)).unwrap_or("").trim();
        let st_type = i_st_type.and_then(|i| rec.get(i)).unwrap_or("").trim();
        let street_full = if !st_name.is_empty() && !st_type.is_empty() {
            format!("{st_name} {st_type}")
        } else {
            st_name.to_string()
        };
        let street_norm_raw = normalize_attribute(&street_full);
        let (street_norm, street_display) = if !is_junk_attribute(&street_norm_raw) {
            (Some(street_norm_raw), Some(street_full))
        } else {
            (None, None)
        };

        let from_num = i_from
            .and_then(|i| rec.get(i))
            .map(normalize_housenumber)
            .filter(|s| !s.is_empty());
        let to_num = i_to
            .and_then(|i| rec.get(i))
            .map(normalize_housenumber)
            .filter(|s| !s.is_empty())
            .or_else(|| from_num.clone());

        let postcode = i_pc
            .and_then(|i| rec.get(i))
            .unwrap_or("")
            .trim()
            .to_string();

        out.push(RawParcel {
            apn_norm,
            apn_display,
            street_norm,
            street_display,
            from_number: from_num,
            to_number: to_num,
            lat,
            lon,
            postcode,
            geometry,
        });
        count += 1;
    }

    info!(path = %path.display(), count, "read CSV parcels");
    Ok(())
}

fn read_parcels_geojson(path: &Path, out: &mut Vec<RawParcel>) -> Result<()> {
    let file = File::open(path).with_context(|| format!("opening parcels GeoJSON {}", path.display()))?;
    let doc: Value = serde_json::from_reader(BufReader::new(file))?;
    let Some(features) = doc.get("features").and_then(Value::as_array) else {
        return Ok(());
    };

    let mut count = 0usize;
    for feat in features {
        let Some(props) = feat.get("properties").and_then(Value::as_object) else {
            continue;
        };
        let Some(geom_val) = feat.get("geometry") else {
            continue;
        };
        let Ok(gj_geom) = serde_json::from_value::<geojson::Geometry>(geom_val.clone()) else {
            continue;
        };
        let Ok(geometry) = Geometry::<f64>::try_from(GeoJson::Geometry(gj_geom)) else {
            continue;
        };
        let Some(c) = geometry.centroid() else {
            continue;
        };
        let (lat, lon) = (c.y(), c.x());
        if !is_valid_lat_lon(lat, lon) {
            continue;
        }

        // Extract Hawaii TMK (`tmk9txt` / `tmk_txt` / `tmk`) or generic APN.
        let raw_apn = ["tmk9txt", "tmk_txt", "cty_tmk", "apn", "blklot", "tmk"]
            .iter()
            .find_map(|k| {
                props.get(*k).and_then(|v| match v {
                    Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
            });
        let Some(raw_apn) = raw_apn else {
            continue;
        };
        let apn_norm = normalize_apn(&raw_apn);
        if apn_norm.is_empty() {
            continue;
        }
        let apn_display = format_hawaii_tmk_if_applicable(&apn_norm, &raw_apn);

        // Optional situs street/number if present in GeoJSON properties
        let street_display = props
            .get("street")
            .or_else(|| props.get("STREET"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let street_norm = street_display
            .as_deref()
            .map(normalize_attribute)
            .filter(|s| !is_junk_attribute(s));
        let from_number = props
            .get("number")
            .or_else(|| props.get("NUMBER"))
            .and_then(Value::as_str)
            .map(normalize_housenumber)
            .filter(|s| !s.is_empty());
        let postcode = props
            .get("postcode")
            .or_else(|| props.get("POSTCODE"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();

        out.push(RawParcel {
            apn_norm,
            apn_display,
            street_norm,
            street_display,
            from_number: from_number.clone(),
            to_number: from_number,
            lat,
            lon,
            postcode,
            geometry,
        });
        count += 1;
    }

    info!(path = %path.display(), count, "read GeoJSON parcels");
    Ok(())
}

/// Format a 9-digit Hawaii TMK `"121010042"` as `"1-2-1-010:042"`.
fn format_hawaii_tmk_if_applicable(norm: &str, raw: &str) -> String {
    if norm.len() == 9 && norm.chars().all(|c| c.is_ascii_digit()) {
        format!(
            "{}-{}-{}-{}:{}",
            &norm[0..1],
            &norm[1..2],
            &norm[2..3],
            &norm[3..6],
            &norm[6..9]
        )
    } else {
        raw.to_string()
    }
}
