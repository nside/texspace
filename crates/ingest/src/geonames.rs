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
        // Optional 16th column (`wiki_links`) populated by `extract_geonames_wiki_and_iata.py`
        // from official GeoNames `alternateNamesV2.zip`.
        let wiki_links: usize = cols.get(15).and_then(|s| s.trim().parse().ok()).unwrap_or(0);

        // Count raw alternate names early as a Wikipedia-notoriety gate so famous cathedrals,
        // mosques, temples, capitols, ruins, forts, and skyscrapers (Kölner Dom, Notre-Dame de
        // Paris, Duomo di Milano, Hagia Sophia, Westminster Abbey, Sagrada Família, Parthenon)
        // are included globally without pulling in hundreds of thousands of tiny local chapels.
        let raw_alt_count_pre = if alt_names.is_empty() {
            0usize
        } else {
            alt_names.split(',').filter(|a| !a.trim().is_empty()).count()
        };
        let is_notable_civic_or_monument = (wiki_links >= 2 && matches!(fclass, "S" | "L" | "T" | "H"))
            || (fclass == "S"
                && ((matches!(
                    fcode,
                    "CH" | "CTHD"
                        | "MSQE"
                        | "TMPL"
                        | "SHRN"
                        | "CAPI"
                        | "GOVL"
                        | "RUIN"
                        | "AMTH"
                        | "PYR"
                        | "BLDG"
                        | "FT"
                        | "HSTS"
                        | "CTRCM"
                        | "ADMF"
                ) && raw_alt_count_pre >= 5)
                    || (matches!(fcode, "CTRCM" | "ADMF" | "CAPI") && {
                        let nl = name.to_ascii_lowercase();
                        nl.contains("reichstag")
                            || nl.contains("parliament")
                            || nl.contains("capitol")
                            || nl.contains("bundestag")
                    })));

        let keep = is_notable_civic_or_monument
            || match fclass {
                "T" => matches!(
                    fcode,
                    "MT" | "PK"
                        | "VLC"
                        | "VAL"
                        | "ISL"
                        | "ISLS"
                        | "BCH"
                        | "CAPE"
                        | "CONE"
                        | "CNYN"
                        | "CRTR"
                        | "MTS"
                        | "PEN"
                        | "PT"
                ),
                "H" => matches!(fcode, "BAY" | "LK" | "HBR" | "LGN" | "COVE" | "FLLS" | "STRT"),
                "L" => matches!(fcode, "PRK" | "RES" | "RESN" | "RESW" | "AMUS"),
                "S" => matches!(
                    fcode,
                    "UNIV"
                        | "AIRP"
                        | "BDG"
                        | "PIER"
                        | "MNMT"
                        | "STDM"
                        | "MUS"
                        | "OBS"
                        | "LTHSE"
                        | "TOWR"
                        | "OPRA"
                        | "RSTN"
                        | "MTRO"
                        | "PAL"
                        | "CSTL"
                        | "GATE"
                        | "ARCH"
                        | "SQR"
                        | "ZOO"
                        | "THTR"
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

        // Selectively include multilingual alternate names (Latin/European/Hawaiian + native CJK/Kana/Hangul)
        // without prematurely breaking before CJK entries (GeoNames lists Latin A-Z before CJK!).
        // Also count total raw `alt_names` as a global Wikipedia notoriety signal (Eiffel Tower,
        // Tokyo Station, Times Square, Sydney Opera House, Brandenburg Gate carry 15–80+ translations).
        let mut raw_alt_count = 0usize;
        let mut latin_alts = 0usize;
        let mut cjk_alts = 0usize;
        for alt in alt_names.split(',') {
            let alt = alt.trim();
            if alt.is_empty() {
                continue;
            }
            raw_alt_count += 1;
            let is_cjk = texspace_text::contains_cjk(alt);
            if is_cjk {
                if cjk_alts >= 10 {
                    continue;
                }
            } else if latin_alts >= 32 {
                continue;
            }
            let char_len = alt.chars().count();
            if char_len < 2 || char_len > 42 || alt.split_whitespace().count() > 5 {
                continue;
            }
            let valid_script = alt.chars().all(|c| {
                c.is_ascii()
                    || texspace_text::is_cjk_char(c)
                    || matches!(
                        c,
                        'ʻ' | '‘' | '’' | 'ā' | 'ē' | 'ī' | 'ō' | 'ū' | 'Ā' | 'Ē' | 'Ī' | 'Ō' | 'Ū'
                            | 'á' | 'é' | 'í' | 'ó' | 'ú' | 'à' | 'è' | 'ì' | 'ò' | 'ù' | 'â' | 'ê'
                            | 'î' | 'ô' | 'û' | 'ä' | 'ë' | 'ï' | 'ö' | 'ü' | 'Ä' | 'Ö' | 'Ü' | 'ß'
                            | 'ñ' | 'Ñ' | 'ç' | 'Ç' | 'å' | 'ø' | 'æ' | 'œ' | 'É' | 'È' | 'Ê' | 'Á'
                            | 'Í' | 'Ó' | 'Ú' | '・' | 'ー'
                    )
            });
            if !valid_script {
                continue;
            }
            let norm = normalize_attribute(alt);
            if norm.chars().count() >= 2
                && (!norm.is_ascii() || norm.len() >= 3)
                && !is_junk_attribute(&norm)
                && attr_set.insert(norm)
            {
                if is_cjk {
                    cjk_alts += 1;
                } else {
                    latin_alts += 1;
                }
            }
        }

        if attr_set.is_empty() {
            continue;
        }

        let pop: f64 = cols[14].parse().unwrap_or(0.0);
        let wiki_notoriety = if wiki_links >= 2 {
            (0.42 + ((wiki_links as f64) + 1.0).ln() * 0.145).clamp(0.48, 0.96)
        } else {
            0.0
        };
        let alt_notoriety = if raw_alt_count >= 2 {
            (0.32 + ((raw_alt_count as f64) + 1.0).ln() * 0.14).clamp(0.35, 0.95)
        } else {
            0.0
        };
        let has_iata_code = fcode == "AIRP"
            && alt_names
                .split(',')
                .any(|a| {
                    let t = a.trim();
                    t.len() == 3 && t.bytes().all(|b| b.is_ascii_uppercase())
                });
        let base_pop = if pop > 0.0 {
            ((pop + 1.0).ln() / 18.0).clamp(0.25, 0.90)
        } else if has_iata_code {
            0.76
        } else if matches!(fcode, "CTRCM" | "ADMF" | "CAPI") && is_notable_civic_or_monument {
            0.78
        } else if matches!(
            fcode,
            "AIRP" | "UNIV" | "VLC" | "VAL" | "PRK" | "BAY" | "HBR" | "TOWR" | "OPRA" | "RSTN"
                | "MTRO" | "MNMT" | "STDM" | "MUS" | "PAL" | "CSTL" | "SQR" | "BDG" | "CH" | "CTHD"
                | "MSQE" | "TMPL" | "RUIN" | "AMTH" | "PYR"
        ) {
            0.48
        } else {
            0.25
        };
        let popularity = base_pop.max(alt_notoriety).max(wiki_notoriety);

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

/// Authoritative populated city record parsed from GeoNames (`feature_class = 'P'`), used to
/// backfill missing Overture city populations across all 127 planet shards.
#[derive(Clone, Debug)]
pub struct GeonamesCity {
    pub gn_id: String,
    pub name: String,
    pub primary_norm: String,
    pub norm_names: Vec<String>,
    pub lat: f64,
    pub lon: f64,
    pub population: u64,
    pub wiki_links: usize,
    pub is_national_capital: bool,
    pub is_admin1_capital: bool,
}

/// Read populated cities (`feature_class = 'P'`, `population >= min_population`) from a GeoNames TSV.
pub fn read_geonames_cities_tsv(path: &Path, min_population: u64) -> Result<Vec<GeonamesCity>> {
    let file = File::open(path).with_context(|| format!("opening GeoNames cities {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut cities = Vec::new();

    for line in reader.lines() {
        let line = line?;
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 15 || cols[6] != "P" {
            continue;
        }
        let pop: u64 = cols[14].parse().unwrap_or(0);
        if pop < min_population {
            continue;
        }
        let lat: f64 = match cols[4].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[5].parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !is_valid_lat_lon(lat, lon) {
            continue;
        }
        let name = cols[1].trim();
        let primary_norm = normalize_attribute(name);
        let mut names: HashSet<String> = HashSet::new();
        for cand in [name, cols[2].trim()] {
            let norm = normalize_attribute(cand);
            if norm.chars().count() >= 2 && !is_junk_attribute(&norm) {
                names.insert(norm);
            }
        }
        // Scan all multilingual alternate names (Latin + CJK + Hebrew + Cyrillic + Arabic)
        // with per-script caps so non-Latin aliases at the end of GeoNames lists aren't dropped.
        let mut latin_n = 0usize;
        let mut non_latin_n = 0usize;
        for alt in cols[3].split(',') {
            let alt = alt.trim();
            if alt.is_empty() || alt.chars().count() > 40 || alt.split_whitespace().count() > 4 {
                continue;
            }
            let is_non_latin = !alt.is_ascii();
            if is_non_latin {
                if non_latin_n >= 24 {
                    continue;
                }
            } else if latin_n >= 24 {
                continue;
            }
            let norm = normalize_attribute(alt);
            if norm.chars().count() >= 2 && !is_junk_attribute(&norm) && names.insert(norm) {
                if is_non_latin {
                    non_latin_n += 1;
                } else {
                    latin_n += 1;
                }
            }
        }
        if names.is_empty() || primary_norm.chars().count() < 2 {
            continue;
        }
        let fcode = cols[7];
        let wiki_links: usize = cols.get(15).and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let mut norm_names: Vec<String> = names.into_iter().collect();
        norm_names.sort();
        cities.push(GeonamesCity {
            gn_id: cols[0].to_string(),
            name: name.to_string(),
            primary_norm,
            norm_names,
            lat,
            lon,
            population: pop,
            wiki_links,
            is_national_capital: fcode == "PPLC",
            is_admin1_capital: fcode == "PPLA",
        });
    }

    info!(count = cities.len(), "loaded GeoNames populated cities");
    Ok(cities)
}
