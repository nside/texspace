use std::path::Path;

use anyhow::{Context, Result};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_text::{is_junk_attribute, normalize_attribute, normalize_housenumber};
use tracing::info;

use crate::RawAddress;

/// Read standard OpenAddresses-schema CSV files (`LON,LAT,NUMBER,STREET,UNIT,CITY,DISTRICT,REGION,POSTCODE`)
/// from a file or directory.
pub fn read_openaddresses_dir(path: &Path) -> Result<Vec<RawAddress>> {
    let mut files = Vec::new();
    if path.is_file() {
        files.push(path.to_path_buf());
    } else if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let p = entry?.path();
            if p.extension().is_some_and(|e| e == "csv") {
                files.push(p);
            }
        }
        files.sort();
    }

    let mut addresses = Vec::new();
    for file in files {
        let mut rdr = csv::ReaderBuilder::new()
            .flexible(true)
            .from_path(&file)
            .with_context(|| format!("opening OA CSV {}", file.display()))?;
        let headers = rdr.headers()?.clone();
        let idx = |names: &[&str]| -> Option<usize> {
            headers
                .iter()
                .position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
        };

        let i_lon = idx(&["LON", "LONGITUDE"]);
        let i_lat = idx(&["LAT", "LATITUDE"]);
        let i_num = idx(&["NUMBER", "HOUSENUMBER"]);
        let i_st = idx(&["STREET"]);
        let i_city = idx(&["CITY"]);
        let i_pc = idx(&["POSTCODE", "ZIP", "ZIPCODE"]);

        let (Some(i_lon), Some(i_lat), Some(i_num), Some(i_st)) = (i_lon, i_lat, i_num, i_st) else {
            continue;
        };

        for rec in rdr.records() {
            let Ok(rec) = rec else {
                continue;
            };
            let lon: f64 = match rec.get(i_lon).and_then(|s| s.trim().parse().ok()) {
                Some(v) => v,
                None => continue,
            };
            let lat: f64 = match rec.get(i_lat).and_then(|s| s.trim().parse().ok()) {
                Some(v) => v,
                None => continue,
            };
            if !is_valid_lat_lon(lat, lon) {
                continue;
            }
            let raw_num = rec.get(i_num).unwrap_or("").trim();
            let raw_st = rec.get(i_st).unwrap_or("").trim();
            let hn = normalize_housenumber(raw_num);
            // Strip embedded sub-premises (`GALILEE RD STE 100`, `PACIFIC ST APT 116`,
            // `BEECHWOOD ST CND 134`, `#4B`) from raw OA `STREET` strings so rooftops attach to
            // the canonical street entity instead of spawning orphan synthetic streets!
            let st_toks = texspace_text::tokenize(raw_st);
            let st_norm = if let Some(sp) = texspace_text::extract_sub_premise(raw_st, &st_toks) {
                st_toks
                    .iter()
                    .enumerate()
                    .filter(|&(idx, _)| idx >= 64 || (sp.token_mask & (1u64 << idx)) == 0)
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                normalize_attribute(raw_st)
            };
            if hn.is_empty() || is_junk_attribute(&st_norm) {
                continue;
            }
            addresses.push(RawAddress {
                street_norm: st_norm,
                street_display: raw_st.to_string(),
                housenumber: hn,
                lat,
                lon,
                postcode: i_pc
                    .and_then(|i| rec.get(i))
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                city: i_city
                    .and_then(|i| rec.get(i))
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            });
        }
    }

    info!(count = addresses.len(), "ingested OpenAddresses rows");
    Ok(addresses)
}
