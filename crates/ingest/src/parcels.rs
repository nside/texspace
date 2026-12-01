use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use geo::{Centroid, Geometry};
use geojson::GeoJson;
use serde_json::{Map, Value};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_spatial::parse_wkt_polygon;
use texspace_text::{is_junk_attribute, normalize_attribute, normalize_housenumber};
use tracing::info;

use crate::RawParcel;

/// Global cadastral / assessor parcel identifier aliases (US counties, NYC BBL, DC SSL,
/// Chicago PIN, Hawaii TMK, France Etalab Cadastre IDU, UK INSPIRE, generic APN/parcel_id).
const APN_KEYS: &[&str] = &[
    "blklot",
    "mapblklot",
    "bbl",
    "apn",
    "apn_num",
    "parcel_id",
    "parcelid",
    "parcel_num",
    "parcel_no",
    "map_par_id",
    "gis_id",
    "pid_long",
    "loc_id",
    "pin",
    "pin10",
    "pin14",
    "ssl",
    "tmk9txt",
    "tmk_txt",
    "cty_tmk",
    "tmk",
    "idu",
    "inspireid",
    "cadastral_id",
    "cadastre_id",
    "prop_id",
    "lot_id",
    "ain",
    "folio",
    "geo_id",
    "acct",
    "pid",
    "tax_coord",
    "site_id",
    "basereg",
    "mapreg",
    "parno",
    "brt_id",
    "identificatielokaalid",
    "lokaalid",
    "gml_id",
    "perceelnummer",
    "id",
];

const COMBINED_ADDR_KEYS: &[&str] = &[
    "address",
    "situs",
    "situs_addr",
    "situs_address",
    "full_addr",
    "full_address",
    "site_addr",
    "site_address",
    "siteadd",
    "premiseadd",
    "prop_addr",
    "street_addr",
    "addr_full",
    "addr_std",
    "addr_source",
    "physical_address",
    "location",
];

/// Normalize an Assessor's Parcel Number (APN), BBL, SSL, PIN, Cadastre IDU, or Hawaii Tax Map Key
/// into a lowercase alphanumeric key (`"7261-001"` -> `"7261001"`, `"1-2-1-010:042"` -> `"121010042"`).
pub fn normalize_apn(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Read parcel polygons from a `.csv`, `.csv.gz`, `.tsv`, `.tsv.gz`, `.geojson`, `.geojson.gz`,
/// `.json`, `.json.gz`, `.ndjson`, or `.ndjson.gz` file — or all matching files in a directory.
pub fn read_parcels_path(path: &Path) -> Result<Vec<RawParcel>> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
    } else if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let p = entry?.path();
            if p.is_file() && detect_parcel_format(&p).is_some() {
                files.push(p);
            }
        }
        files.sort();
    }

    let mut parcels = Vec::new();
    for file in files {
        match detect_parcel_format(&file) {
            Some(ParcelFormat::Csv(gz)) => read_parcels_delimited(&file, b',', gz, &mut parcels)?,
            Some(ParcelFormat::Tsv(gz)) => read_parcels_delimited(&file, b'\t', gz, &mut parcels)?,
            Some(ParcelFormat::GeoJson(gz)) => read_parcels_geojson(&file, gz, &mut parcels)?,
            Some(ParcelFormat::NdJson(gz)) => read_parcels_ndjson(&file, gz, &mut parcels)?,
            None => {}
        }
    }

    info!(count = parcels.len(), "ingested parcel polygons");
    Ok(parcels)
}

#[derive(Clone, Copy)]
enum ParcelFormat {
    Csv(bool),
    Tsv(bool),
    GeoJson(bool),
    NdJson(bool),
}

fn detect_parcel_format(path: &Path) -> Option<ParcelFormat> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name.ends_with(".csv.gz") {
        Some(ParcelFormat::Csv(true))
    } else if name.ends_with(".csv") {
        Some(ParcelFormat::Csv(false))
    } else if name.ends_with(".tsv.gz") {
        Some(ParcelFormat::Tsv(true))
    } else if name.ends_with(".tsv") {
        Some(ParcelFormat::Tsv(false))
    } else if name.ends_with(".ndjson.gz") || name.ends_with(".geojsonseq.gz") || name.ends_with(".jsonl.gz") {
        Some(ParcelFormat::NdJson(true))
    } else if name.ends_with(".ndjson") || name.ends_with(".geojsonseq") || name.ends_with(".jsonl") {
        Some(ParcelFormat::NdJson(false))
    } else if name.ends_with(".geojson.gz") || name.ends_with(".json.gz") {
        Some(ParcelFormat::GeoJson(true))
    } else if name.ends_with(".geojson") || name.ends_with(".json") {
        Some(ParcelFormat::GeoJson(false))
    } else {
        None
    }
}

fn open_maybe_gz(path: &Path, gz: bool) -> Result<Box<dyn Read>> {
    let file = File::open(path).with_context(|| format!("opening parcels {}", path.display()))?;
    if gz {
        Ok(Box::new(GzDecoder::new(BufReader::with_capacity(256 * 1024, file))))
    } else {
        Ok(Box::new(BufReader::with_capacity(256 * 1024, file)))
    }
}

/// Split a combined street address like `"350 FIFTH AVENUE"` or `"12-14 RUE DE RIVOLI"` into
/// `(housenumber, street)`. Returns `(None, None)` if no leading numeric house number is found.
fn split_combined_situs(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("").trim();
    let rest_raw = parts.next().unwrap_or("").trim();
    // Strip fixed-width padded city/zip or comma suffixes like
    // `"11350 W CIVIC CENTER DR   AVONDALE  85323"` or `"123 MAIN ST, PHOENIX"`.
    let rest = rest_raw
        .split("  ")
        .next()
        .unwrap_or(rest_raw)
        .split(',')
        .next()
        .unwrap_or(rest_raw)
        .trim();
    if rest.is_empty() || !first.chars().any(|c| c.is_ascii_digit()) {
        return (None, None);
    }
    // Avoid misclassifying highway names like `"1ST AVE"` as house number `"1"` + `"AVE"`.
    let fl = first.to_ascii_lowercase();
    if fl.ends_with("st") || fl.ends_with("nd") || fl.ends_with("rd") || fl.ends_with("th") {
        return (None, None);
    }
    // Support range `"100-104 MAIN ST"` by keeping the starting number.
    let hn_part = first.split(['-', '–']).next().unwrap_or(first);
    let hn = normalize_housenumber(hn_part);
    if hn.is_empty() {
        return (None, None);
    }
    (Some(hn), Some(rest.to_string()))
}

fn read_parcels_delimited(
    path: &Path,
    delimiter: u8,
    gz: bool,
    out: &mut Vec<RawParcel>,
) -> Result<()> {
    let reader = open_maybe_gz(path, gz)?;
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .from_reader(reader);
    let headers = rdr.headers()?.clone();
    let col = |names: &[&str]| -> Option<usize> {
        for n in names {
            if let Some(pos) = headers.iter().position(|h| h.trim().eq_ignore_ascii_case(n)) {
                return Some(pos);
            }
        }
        None
    };

    let i_blklot = col(APN_KEYS);
    let apn_is_tmk = i_blklot
        .and_then(|i| headers.get(i))
        .is_some_and(|h| h.to_ascii_lowercase().contains("tmk"));
    let i_block = col(&["block_num"]);
    let i_lot = col(&["lot_num"]);
    let i_active = col(&["active"]);
    let i_from = col(&["from_address_num", "number", "housenumber", "house_num", "addr_num"]);
    let i_to = col(&["to_address_num"]);
    let i_st_name = col(&["street_name", "street", "st_name", "str_name"]);
    let i_st_type = col(&["street_type", "st_type"]);
    let i_combined = col(COMBINED_ADDR_KEYS);
    let i_shape = col(&["shape", "wkt", "geometry", "the_geom", "geom"]);
    let i_lat = col(&["centroid_latitude", "lat", "latitude"]);
    let i_lon = col(&["centroid_longitude", "lon", "longitude", "lng"]);
    let i_pc = col(&["zip_code", "zipcode", "zip", "postcode", "postal_code"]);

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
            _ if apn_is_tmk => format_hawaii_tmk(&apn_norm, raw_apn),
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
        let mut street_full = if !st_name.is_empty() && !st_type.is_empty() {
            format!("{st_name} {st_type}")
        } else {
            st_name.to_string()
        };
        let mut from_num = i_from
            .and_then(|i| rec.get(i))
            .map(normalize_housenumber)
            .filter(|s| !s.is_empty());

        if street_full.is_empty() {
            if let Some(comb) = i_combined.and_then(|i| rec.get(i)) {
                let (hn_c, st_c) = split_combined_situs(comb);
                if from_num.is_none() {
                    from_num = hn_c;
                }
                if let Some(s) = st_c {
                    street_full = s;
                }
            }
        }

        let street_norm_raw = normalize_attribute(&street_full);
        let (street_norm, street_display) = if !is_junk_attribute(&street_norm_raw) {
            (Some(street_norm_raw), Some(street_full))
        } else {
            (None, None)
        };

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

    info!(path = %path.display(), count, "read delimited parcels");
    Ok(())
}

fn prop_str_ci(props: &Map<String, Value>, keys: &[&str]) -> Option<(String, String)> {
    for &wanted in keys {
        for (k, v) in props {
            if k.eq_ignore_ascii_case(wanted) {
                match v {
                    Value::String(s) if !s.trim().is_empty() => {
                        return Some((k.clone(), s.trim().to_string()));
                    }
                    Value::Number(n) => {
                        return Some((k.clone(), n.to_string()));
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

fn parse_geojson_feature(feat: &Value) -> Option<RawParcel> {
    let props = feat.get("properties").and_then(Value::as_object)?;
    let geom_val = feat.get("geometry")?;
    let gj_geom = serde_json::from_value::<geojson::Geometry>(geom_val.clone()).ok()?;
    let geometry = Geometry::<f64>::try_from(GeoJson::Geometry(gj_geom)).ok()?;
    let c = geometry.centroid()?;
    let (lat, lon) = (c.y(), c.x());
    if !is_valid_lat_lon(lat, lon) {
        return None;
    }

    // Check top-level GeoJSON `feature.id` as fallback when properties don't contain an ID.
    let (apn_key, raw_apn) = prop_str_ci(props, APN_KEYS).or_else(|| {
        feat.get("id").and_then(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Some(("id".to_string(), s.trim().to_string())),
            Value::Number(n) => Some(("id".to_string(), n.to_string())),
            _ => None,
        })
    })?;
    let apn_norm = normalize_apn(&raw_apn);
    if apn_norm.is_empty() {
        return None;
    }
    let apn_display = if apn_key.to_ascii_lowercase().contains("tmk") {
        format_hawaii_tmk(&apn_norm, &raw_apn)
    } else {
        raw_apn
    };

    let mut street_display = prop_str_ci(
        props,
        &[
            "street",
            "street_name",
            "st_name",
            "streetname",
            "situs_stre",
            "situs_street",
            "situs_str",
        ],
    )
    .map(|(_, v)| v);
    let mut from_number = prop_str_ci(
        props,
        &[
            "number",
            "housenumber",
            "from_address_num",
            "house_num",
            "civic_number",
            "situs_num",
            "situs_no",
            "addr_num",
        ],
    )
    .map(|(_, v)| normalize_housenumber(&v))
    .filter(|s| !s.is_empty());

    if street_display.is_none() {
        if let Some((_, comb)) = prop_str_ci(props, COMBINED_ADDR_KEYS) {
            let (hn_c, st_c) = split_combined_situs(&comb);
            if from_number.is_none() {
                from_number = hn_c;
            }
            street_display = st_c;
        }
    }

    let street_norm = street_display
        .as_deref()
        .map(normalize_attribute)
        .filter(|s| !is_junk_attribute(s));
    let postcode = prop_str_ci(
        props,
        &[
            "postcode",
            "zip_code",
            "zipcode",
            "zip",
            "postal_code",
            "situs_zip",
            "physical_zip",
            "szip",
            "citystzip",
        ],
    )
    .map(|(k, v)| {
        if k.eq_ignore_ascii_case("citystzip") {
            v.split_whitespace()
                .rev()
                .find(|t| t.len() >= 5 && t.chars().take(5).all(|c| c.is_ascii_digit()))
                .map(|t| t.chars().take(5).collect())
                .unwrap_or_default()
        } else {
            v
        }
    })
    .unwrap_or_default();

    Some(RawParcel {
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
    })
}

fn read_parcels_geojson(path: &Path, gz: bool, out: &mut Vec<RawParcel>) -> Result<()> {
    let reader = open_maybe_gz(path, gz)?;
    let doc: Value = serde_json::from_reader(reader)?;
    let Some(features) = doc.get("features").and_then(Value::as_array) else {
        return Ok(());
    };
    let mut count = 0usize;
    for feat in features {
        if let Some(p) = parse_geojson_feature(feat) {
            out.push(p);
            count += 1;
        }
    }
    info!(path = %path.display(), count, "read GeoJSON parcels");
    Ok(())
}

fn read_parcels_ndjson(path: &Path, gz: bool, out: &mut Vec<RawParcel>) -> Result<()> {
    let reader = BufReader::with_capacity(256 * 1024, open_maybe_gz(path, gz)?);
    let mut count = 0usize;
    for line_res in reader.lines() {
        let line = line_res?;
        let trimmed = line.trim().trim_start_matches('\x1e');
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(feat) = serde_json::from_str::<Value>(trimmed) {
            if let Some(p) = parse_geojson_feature(&feat) {
                out.push(p);
                count += 1;
            }
        }
    }
    info!(path = %path.display(), count, "read NDJSON parcels");
    Ok(())
}

/// Format a 9-digit Hawaii TMK `"121010042"` as `"1-2-1-010:042"`.
fn format_hawaii_tmk(norm: &str, raw: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    #[test]
    fn parcels_ingest_supports_nyc_csv_combined_situs_and_gzipped_cadastre_geojson() {
        let dir = std::env::temp_dir().join(format!("texspace_parcels_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. NYC MapPLUTO-style CSV (`BBL`, combined `Address`, `ZipCode`, `WKT`)
        let nyc_csv = dir.join("nyc.csv");
        std::fs::write(
            &nyc_csv,
            "BBL,Address,ZipCode,WKT\n\
             1008350041,350 FIFTH AVENUE,10118,\"POLYGON ((-73.9862 40.7481, -73.9852 40.7481, -73.9852 40.7488, -73.9862 40.7488, -73.9862 40.7481))\"\n",
        )
        .unwrap();
        let nyc = read_parcels_path(&nyc_csv).unwrap();
        assert_eq!(nyc.len(), 1);
        assert_eq!(nyc[0].apn_norm, "1008350041");
        assert_eq!(nyc[0].apn_display, "1008350041");
        assert_eq!(nyc[0].from_number.as_deref(), Some("350"));
        assert_eq!(nyc[0].street_norm.as_deref(), Some("5th ave"));
        assert_eq!(nyc[0].postcode, "10118");

        // 2. French Etalab Cadastre gzipped GeoJSON (`id` property, no Hawaii TMK mangling)
        let fr_gz = dir.join("cadastre-75.geojson.gz");
        let geojson_str = r#"{"type":"FeatureCollection","features":[{"type":"Feature","id":"75107000CR0001","properties":{"id":"75107000CR0001","commune":"75107","section":"CR","numero":"0001"},"geometry":{"type":"Polygon","coordinates":[[[2.2940,48.8580],[2.2950,48.8580],[2.2950,48.8588],[2.2940,48.8588],[2.2940,48.8580]]]}}]}"#;
        {
            let f = File::create(&fr_gz).unwrap();
            let mut enc = GzEncoder::new(f, Compression::default());
            enc.write_all(geojson_str.as_bytes()).unwrap();
            enc.finish().unwrap();
        }
        let fr = read_parcels_path(&fr_gz).unwrap();
        assert_eq!(fr.len(), 1);
        assert_eq!(fr[0].apn_norm, "75107000cr0001");
        assert_eq!(fr[0].apn_display, "75107000CR0001");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
