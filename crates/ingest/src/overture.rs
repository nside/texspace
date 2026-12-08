use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Coord, Geometry, LineString, MultiLineString, Point, Polygon};
use s2rst::s2::{CellId, LatLng, Level};
use texspace_spatial::wkt::parse_wkt;
use texspace_text::{
    decompound_street_variants, is_bare_street_affix, is_junk_attribute, normalize_attribute,
    strip_directional_affix,
};
use tracing::info;

use crate::model::{Layer, RawEntity, Source};

/// Stream high-confidence Overture Maps Places exported as TSV:
/// `id \t name \t category \t confidence \t lat \t lon [\t alt_names [\t brand]]`
///
/// Supports optional 7th column `alt_names` (`|`-separated, e.g. English/Romanized names
/// alongside native CJK/Cyrillic `names.primary`) and optional 8th column `brand`
/// (`brand.names.primary`) so branded branches (`"Hilton San Francisco Union Square"`,
/// `"Tesco Express"`, `"Starbucks UK"`, `"Carrefour City"`) also index cleanly under their brand.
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

        // Reject obvious social/URL spam (`Number10.gov.uk`, `Tour Eiffel Paris France,,`, `http://...`).
        let name_lower = name.to_ascii_lowercase();
        if name.contains(",,")
            || name_lower.contains("http://")
            || name_lower.contains("https://")
            || name_lower.contains("www.")
            || name_lower.ends_with(".com")
            || name_lower.ends_with(".org")
            || name_lower.ends_with(".gov")
            || name_lower.ends_with(".gov.uk")
        {
            continue;
        }

        let brand_raw = cols.get(7).map(|s| s.trim()).unwrap_or("");
        let has_brand = !brand_raw.is_empty();
        let Some(layer) = keep_and_classify_overture_category(category, name, conf, has_brand) else {
            continue;
        };

        let norm = normalize_attribute(name);
        if norm.chars().count() < 2
            || (norm.is_ascii() && norm.len() < 4)
            || is_junk_attribute(&norm)
            || is_bare_street_affix(&norm)
        {
            continue;
        }
        if norm.chars().all(|c| c.is_ascii_digit() || c == ' ') {
            continue;
        }

        let mut attrs = vec![norm.clone()];
        // Index school/facility short aliases without trailing "school" (e.g. `"oak elementary"`).
        for suffix in [
            " school",
            " hospital",
            " medical center",
            " health center",
            " airport",
            " international airport",
            " station",
        ] {
            if let Some(stem) = norm.strip_suffix(suffix) {
                let stem = stem.trim();
                if stem.len() >= 6 && stem.contains(' ') && !is_junk_attribute(stem) {
                    attrs.push(stem.to_string());
                }
            }
        }
        // Optional dual-script / alternate names column (`|`-separated).
        if let Some(alt_raw) = cols.get(6) {
            for piece in alt_raw.split('|') {
                let an = normalize_attribute(piece);
                if an.chars().count() >= 2
                    && (!an.is_ascii() || an.len() >= 4)
                    && !is_junk_attribute(&an)
                    && !is_bare_street_affix(&an)
                {
                    attrs.push(an);
                }
            }
        }
        // Optional canonical brand alias (`brand.names.primary`, 8th column) plus name-based
        // parent-brand extraction for flagship hospitality/retail chains whose Overture `brand`
        // column is empty (`"DoubleTree by Hilton Hotel SF Airport"` -> `"hilton"`, `"doubletree"`).
        let mut brand_forms: Vec<String> = Vec::new();
        if has_brand {
            let bn = normalize_attribute(brand_raw);
            brand_forms.push(bn.clone());
            // Note: `normalize_attribute` strips `&`, so `"Hilton Hotels & Resorts"` becomes
            // `"hilton hotels resorts"`! Match both stripped and `"and"` variants cleanly.
            for suf in [
                " hotels resorts",
                " hotels and resorts",
                " hotel resort",
                " hotel and resort",
                " garden inn",
                " grand vacations",
                " hotels",
                " hotel",
                " express",
                " extra",
                " metro",
                " city",
                " market",
                " contact",
                " coffee",
                " coffee company",
                " cafe",
                " uk",
                " usa",
            ] {
                if let Some(stem) = bn.strip_suffix(suf) {
                    let stem = stem.trim();
                    if stem.len() >= 4 {
                        brand_forms.push(stem.to_string());
                    }
                }
            }
        }
        // Parent-brand family extraction from normalized place name when brand is empty or sub-brand.
        for &(needle, parent_brand) in &[
            ("by hilton", "hilton"),
            ("hilton ", "hilton"),
            ("doubletree", "hilton"),
            ("hampton inn", "hilton"),
            ("home2 suites", "hilton"),
            ("embassy suites", "hilton"),
            ("waldorf astoria", "hilton"),
            ("by marriott", "marriott"),
            ("courtyard by marriott", "marriott"),
            ("marriott ", "marriott"),
            ("hyatt ", "hyatt"),
            ("starbucks", "starbucks"),
            ("mcdonalds", "mcdonalds"),
            ("7 eleven", "7 eleven"),
            ("tesco ", "tesco"),
            ("carrefour ", "carrefour"),
        ] {
            if norm.contains(needle) {
                brand_forms.push(parent_brand.to_string());
            }
        }
        for form in brand_forms {
            if form.chars().count() >= 2
                && (!form.is_ascii() || form.len() >= 3)
                && !form.chars().all(|c| c.is_ascii_digit() || c == ' ')
                && !is_junk_attribute(&form)
                && !is_bare_street_affix(&form)
                && !is_generic_brand_word(&form)
            {
                attrs.push(form);
            }
        }
        attrs.sort();
        attrs.dedup();

        let is_osm = id.starts_with("osm:");
        // Raw OSM `aeroway=aerodrome` extracts contain thousands of tiny rural/private grass
        // airstrips (`Santa Rosa`, `Aripuanã`) without passenger prominence; OurAirports +
        // Wikidata already cover authoritative global commercial airports.
        if is_osm && category.to_ascii_lowercase().contains("airport") {
            continue;
        }
        let popularity = if is_osm {
            // Calibrate raw OSM POI popularity strictly below Wikidata global landmarks (`0.70–0.95`)
            // and cities/boroughs (`0.60–0.95`), and `<= 0.58` so ungrounded fictional OSM attractions
            // never trip false-positive hallucinations while exact civic/commercial POI queries still win!
            match layer {
                Layer::Campus => 0.52,
                Layer::Landmark => 0.50,
                _ => 0.45,
            }
        } else {
            let cat_boost = match layer {
                Layer::Campus => 0.25,
                Layer::Landmark => 0.15,
                _ => 0.0,
            };
            (conf * 0.55 + cat_boost).clamp(0.15, 0.85)
        };

        let source = if is_osm {
            Source::Osm
        } else {
            Source::Overture
        };
        out.push(RawEntity {
            source,
            layer,
            source_id: if is_osm {
                id.to_string()
            } else {
                format!("ov:{id}")
            },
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

/// Stream Overture Maps Divisions (`theme=divisions` joined with `division_area`) exported as TSV:
/// `id \t subtype \t name \t alt_names \t shortcode \t country \t region \t population \t lat \t lon \t wkt`
///
/// Produces global `Country` / `Region` / `County` / `Locality` / `Macrohood` / `Neighbourhood`
/// entities with dual-script attributes (native + English/common names + ISO shortcodes) and
/// polygon footprints.
pub fn read_overture_divisions_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path)
        .with_context(|| format!("opening Overture divisions TSV {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if idx == 0 && line.starts_with("id\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 10 {
            continue;
        }
        let id = cols[0].trim();
        let subtype = cols[1].trim().to_ascii_lowercase();
        let name = cols[2].trim();
        let alt_raw = cols[3].trim();
        let shortcode = cols[4].trim();
        let _country = cols[5].trim();
        let _region = cols[6].trim();
        let pop_raw: f64 = cols[7].trim().parse().unwrap_or(0.0);
        let lat: f64 = match cols[8].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[9].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let wkt_raw = cols.get(10).copied().unwrap_or("").trim();

        if name.is_empty() || !lat.is_finite() || !lon.is_finite() {
            continue;
        }

        let Some(layer) = map_overture_division_subtype(&subtype) else {
            continue;
        };

        let mut attrs = Vec::new();
        let primary_norm = normalize_attribute(name);
        if !primary_norm.is_empty() && !is_junk_attribute(&primary_norm) {
            // Also index bare 2+ char CJK city/prefecture stems (`台北市` -> `台北`, `東京都` -> `東京`,
            // `北京市` -> `北京`, `上海市` -> `上海`, `大阪市` -> `大阪`) so informal queries like
            // `台北101` or `東京タワー` route and resolve naturally.
            if matches!(layer, Layer::Locality | Layer::Region)
                && texspace_text::contains_cjk(&primary_norm)
                && primary_norm.chars().count() >= 3
            {
                if let Some(stem) = primary_norm
                    .strip_suffix('市')
                    .or_else(|| primary_norm.strip_suffix('都'))
                    .or_else(|| primary_norm.strip_suffix('府'))
                    .or_else(|| primary_norm.strip_suffix('省'))
                    .or_else(|| primary_norm.strip_suffix('県'))
                    .or_else(|| primary_norm.strip_suffix('縣'))
                {
                    if stem.chars().count() >= 2 && !is_junk_attribute(stem) {
                        attrs.push(stem.to_string());
                    }
                }
            }
            attrs.push(primary_norm);
        }
        if !shortcode.is_empty() {
            let sc_norm = normalize_attribute(shortcode);
            if sc_norm.len() >= 2 && !is_bare_street_affix(&sc_norm) {
                attrs.push(sc_norm);
            }
            if layer == Layer::Country {
                for extra in country_extra_aliases(shortcode) {
                    attrs.push(normalize_attribute(extra));
                }
            }
        }
        for piece in alt_raw.split('|') {
            let an = normalize_attribute(piece);
            if an.chars().count() >= 2
                && !is_junk_attribute(&an)
                && !is_bare_street_affix(&an)
            {
                attrs.push(an);
            }
        }
        attrs.sort();
        attrs.dedup();
        if attrs.is_empty() {
            continue;
        }

        let geometry = if !wkt_raw.is_empty() {
            parse_wkt(wkt_raw).unwrap_or_else(|| Geometry::Point(Point::new(lon, lat)))
        } else {
            Geometry::Point(Point::new(lon, lat))
        };

        let base_pop = match layer {
            Layer::Country => 0.92,
            Layer::Region => 0.80,
            Layer::County => 0.55,
            Layer::Locality => {
                // Separate Overture `localadmin` (US civil townships like `Center`, `Washington`)
                // below incorporated `locality` cities so townships never eclipse cities in PIP.
                if subtype == "localadmin" { 0.44 } else { 0.55 }
            }
            Layer::Macrohood => 0.42,
            Layer::Neighbourhood => 0.36,
            Layer::Microhood => 0.30,
            _ => 0.40,
        };
        let popularity = if pop_raw > 0.0 {
            ((pop_raw + 1.0).ln() / 17.5).clamp(base_pop * 0.65, 0.98)
        } else {
            base_pop
        };

        let point_radius_m = if wkt_raw.is_empty() {
            // Megacities whose Overture `locality` row lacks a `division_area` polygon (e.g.
            // London 8.9M, Tokyo 13.6M, Berlin locality 3.8M) need population-scaled S2 radii
            // so inner wards, landmarks, and streets intersect their enclosing metropolis cleanly.
            if pop_raw >= 5_000_000.0 {
                25_000.0
            } else if pop_raw >= 1_000_000.0 {
                18_000.0
            } else if pop_raw >= 250_000.0 {
                12_000.0
            } else if pop_raw >= 50_000.0 {
                7_500.0
            } else {
                layer.default_point_radius_m()
            }
        } else {
            layer.default_point_radius_m()
        };

        out.push(RawEntity {
            source: Source::Overture,
            layer,
            source_id: format!("ovdiv:{id}"),
            name: name.to_string(),
            shortcode: shortcode.to_string(),
            lat,
            lon,
            popularity,
            attributes: attrs,
            parents: Vec::new(),
            geometry,
            point_radius_m,
        });
    }

    info!(count = out.len(), path = %path.display(), "ingested Overture Maps divisions");
    Ok(out)
}

/// Stream Overture-synthesized global PostalCode polygons exported as TSV:
/// `postcode \t city \t country \t lat \t lon \t min_lat \t min_lon \t max_lat \t max_lon \t count`
///
/// Gives every country (UK `SW1A 1AA` + outward `SW1A`, Germany `10115`, France `75001`,
/// Japan `150-0002`, Canada `M5V 3L9` + `M5V`, Australia `2000`, US ZIPs) accurate S2 polygons.
pub fn read_overture_postcodes_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path)
        .with_context(|| format!("opening Overture postcodes TSV {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if idx == 0 && line.starts_with("postcode\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 10 {
            continue;
        }
        let pc = cols[0].trim();
        let country = cols[2].trim();
        let lat: f64 = match cols[3].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[4].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let min_la: f64 = cols[5].trim().parse().unwrap_or(lat);
        let min_lo: f64 = cols[6].trim().parse().unwrap_or(lon);
        let max_la: f64 = cols[7].trim().parse().unwrap_or(lat);
        let max_lo: f64 = cols[8].trim().parse().unwrap_or(lon);
        let cnt: f64 = cols[9].trim().parse().unwrap_or(1.0);

        let pc_norm = normalize_attribute(pc);
        if pc_norm.len() < 3 || pc_norm.len() > 12 {
            continue;
        }
        // Clamp outlier-inflated postcode bboxes around the median/mean centroid instead of
        // silently dropping them (prevents deleting 574 major postcodes like `99709` AK with
        // 12,558 rooftops at 65°N or `75758` TX with 5,668 rooftops and 1 mislocated address!).
        let (min_la, max_la) = if (max_la - min_la) > 2.5 {
            ((lat - 0.35).max(-89.9), (lat + 0.35).min(89.9))
        } else {
            (min_la, max_la)
        };
        let (min_lo, max_lo) = if (max_lo - min_lo) > 2.5 {
            let half_lo = (0.35 / lat.to_radians().cos().abs().max(0.25)).min(1.2);
            ((lon - half_lo).max(-180.0), (lon + half_lo).min(180.0))
        } else {
            (min_lo, max_lo)
        };

        let mut attrs = vec![pc_norm.clone()];
        // Index compact spaceless form (`"sw1a 1aa"` -> `"sw1a1aa"`, `"m5v 3l9"` -> `"m5v3l9"`, `"150 0002"` -> `"1500002"`).
        if pc_norm.contains(' ') {
            let compact: String = pc_norm.chars().filter(|&c| c != ' ').collect();
            if compact.len() >= 4 {
                attrs.push(compact);
            }
        }
        attrs.sort();
        attrs.dedup();

        // Choose smart padding when a postal code is represented by a single centroid point
        // (e.g. GeoNames ZIP/PLZ/PIN vs granular UK/CA/NL street-block full postcodes):
        //   - Existing multi-address polygon (`span > 0`): tight 0.003° (~330 m) pad.
        //   - Granular street-block full postcode (UK `sw1a 2aa`, CA `m5v 3l9`, NL `1012 lg`): 0.0025° (~280 m).
        //   - Single-point district/ZIP centroid (US `89109`/`19106`, DE `10117`, JP `100-0005`, IN `110001`): 0.018° (~2 km).
        let is_single_point = (max_la - min_la).abs() < 1e-6 && (max_lo - min_lo).abs() < 1e-6;
        let is_granular_block_pc = pc_norm.len() >= 6
            && pc_norm.bytes().any(|b| b.is_ascii_alphabetic())
            && pc_norm.bytes().any(|b| b.is_ascii_digit());
        let pad = if !is_single_point {
            0.003
        } else if is_granular_block_pc {
            0.0025
        } else {
            0.018
        };
        let la0 = min_la - pad;
        let lo0 = min_lo - pad;
        let la1 = max_la + pad;
        let lo1 = max_lo + pad;
        let poly = Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (lo0, la0),
                (lo1, la0),
                (lo1, la1),
                (lo0, la1),
                (lo0, la0),
            ]),
            vec![],
        ));

        let popularity = (0.30 + (cnt + 1.0).ln() * 0.04).clamp(0.30, 0.58);
        out.push(RawEntity {
            source: Source::Overture,
            layer: Layer::PostalCode,
            source_id: format!("ovpc:{country}:{pc_norm}"),
            name: pc.to_string(),
            shortcode: String::new(),
            lat,
            lon,
            popularity,
            attributes: attrs,
            parents: Vec::new(),
            geometry: poly,
            point_radius_m: Layer::PostalCode.default_point_radius_m(),
        });
    }

    info!(count = out.len(), path = %path.display(), "ingested Overture-synthesized postcodes");
    Ok(out)
}

/// Stream Overture Maps Transportation Road Segments (`theme=transportation/type=segment`)
/// exported as TSV:
/// `name \t alt_names \t class \t lat \t lon \t wkt`
///
/// Merges sibling road segments sharing `(normalized_name, S2_Level_10_cell)` into compact
/// `MultiLineString` street entities (identical to `osm.rs`), indexing primary names, dual-script
/// English/Romanized aliases, directional-stripped aliases, and Germanic/European decompounded aliases.
pub fn read_overture_roads_tsv(path: &Path) -> Result<Vec<RawEntity>> {
    let file = File::open(path)
        .with_context(|| format!("opening Overture roads TSV {}", path.display()))?;
    let reader = BufReader::new(file);

    struct StreetAccum {
        display_name: String,
        class_pop: f64,
        attrs: Vec<String>,
        lines: Vec<LineString<f64>>,
        sum_lat: f64,
        sum_lon: f64,
        count: usize,
    }

    let mut groups: HashMap<(String, u64), StreetAccum> = HashMap::new();

    for (idx, line) in reader.lines().enumerate() {
        let line = line?;
        if idx == 0 && line.starts_with("name\t") {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 6 {
            continue;
        }
        let name = cols[0].trim();
        let alt_raw = cols[1].trim();
        let class = cols[2].trim();
        let lat: f64 = match cols[3].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let lon: f64 = match cols[4].trim().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let wkt = cols[5].trim();
        if name.is_empty() || !lat.is_finite() || !lon.is_finite() {
            continue;
        }
        let norm = normalize_attribute(name);
        if norm.is_empty() || is_junk_attribute(&norm) || is_bare_street_affix(&norm) {
            continue;
        }

        let cell10 = CellId::from_lat_lng(&LatLng::from_degrees(lat, lon))
            .parent_at_level(Level::new(10))
            .0;
        let pop = road_class_popularity(class);

        let entry = groups.entry((norm.clone(), cell10)).or_insert_with(|| {
            let mut attrs = vec![norm.clone()];
            if let Some(nodir) = strip_directional_affix(&norm) {
                if !is_bare_street_affix(&nodir) {
                    attrs.push(nodir);
                }
            }
            for v in decompound_street_variants(&norm) {
                if !is_bare_street_affix(&v) {
                    attrs.push(v);
                }
            }
            StreetAccum {
                display_name: name.to_string(),
                class_pop: pop,
                attrs,
                lines: Vec::new(),
                sum_lat: 0.0,
                sum_lon: 0.0,
                count: 0,
            }
        });

        if pop > entry.class_pop {
            entry.class_pop = pop;
        }
        if !alt_raw.is_empty() {
            for piece in alt_raw.split('|') {
                let an = normalize_attribute(piece);
                if an.chars().count() >= 2
                    && !is_junk_attribute(&an)
                    && !is_bare_street_affix(&an)
                    && !entry.attrs.contains(&an)
                {
                    entry.attrs.push(an.clone());
                    for v in decompound_street_variants(&an) {
                        if !entry.attrs.contains(&v) {
                            entry.attrs.push(v);
                        }
                    }
                }
            }
        }
        if !wkt.is_empty() {
            if let Some(geom) = parse_wkt(wkt) {
                match geom {
                    Geometry::LineString(ls) if ls.0.len() >= 2 => entry.lines.push(ls),
                    Geometry::MultiLineString(mls) => {
                        for ls in mls.0 {
                            if ls.0.len() >= 2 {
                                entry.lines.push(ls);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        entry.sum_lat += lat;
        entry.sum_lon += lon;
        entry.count += 1;
    }

    let mut out = Vec::with_capacity(groups.len());
    for ((norm, cell10), mut acc) in groups {
        acc.attrs.sort();
        acc.attrs.dedup();
        let lat = acc.sum_lat / (acc.count.max(1) as f64);
        let lon = acc.sum_lon / (acc.count.max(1) as f64);
        let geometry = if acc.lines.len() == 1 {
            Geometry::LineString(acc.lines.pop().unwrap())
        } else if acc.lines.len() > 1 {
            Geometry::MultiLineString(MultiLineString::new(acc.lines))
        } else {
            Geometry::LineString(LineString::new(vec![Coord { x: lon, y: lat }]))
        };
        out.push(RawEntity {
            source: Source::Osm,
            layer: Layer::Street,
            source_id: format!("ovrd:{cell10:x}:{norm}"),
            name: acc.display_name,
            shortcode: String::new(),
            lat,
            lon,
            popularity: acc.class_pop,
            attributes: acc.attrs,
            parents: Vec::new(),
            geometry,
            point_radius_m: 150.0,
        });
    }

    info!(merged_streets = out.len(), path = %path.display(), "ingested merged Overture Maps roads");
    Ok(out)
}

fn map_overture_division_subtype(subtype: &str) -> Option<Layer> {
    match subtype {
        "country" => Some(Layer::Country),
        "region" | "dependency" => Some(Layer::Region),
        "county" => Some(Layer::County),
        "locality" | "localadmin" => Some(Layer::Locality),
        "macrohood" => Some(Layer::Macrohood),
        "neighborhood" | "neighbourhood" => Some(Layer::Neighbourhood),
        "microhood" => Some(Layer::Microhood),
        "postalcode" => Some(Layer::PostalCode),
        _ => None,
    }
}

fn road_class_popularity(class: &str) -> f64 {
    match class {
        "motorway" | "trunk" => 0.62,
        "primary" => 0.56,
        "secondary" => 0.50,
        "tertiary" => 0.44,
        "residential" | "living_street" | "pedestrian" => 0.36,
        _ => 0.32,
    }
}

fn is_generic_brand_word(norm: &str) -> bool {
    matches!(
        norm,
        "hotel"
            | "hotels"
            | "cafe"
            | "coffee"
            | "restaurant"
            | "store"
            | "shop"
            | "market"
            | "supermarket"
            | "pharmacy"
            | "bank"
            | "school"
            | "hospital"
            | "clinic"
            | "park"
            | "station"
            | "airport"
            | "museum"
            | "library"
            | "church"
            | "center"
            | "centre"
            | "plaza"
            | "mall"
    )
}

fn keep_and_classify_overture_category(
    cat: &str,
    name: &str,
    conf: f64,
    has_brand: bool,
) -> Option<Layer> {
    let c = cat.to_ascii_lowercase();
    if c.contains("dental")
        || c.contains("medical_spa")
        || c.contains("gas_station")
        || c.contains("atm")
        || c.contains("parking")
        || c.contains("storage")
        || c.contains("salon")
        || c.contains("beauty")
        || c.contains("barber")
        || c.contains("nail")
        || c.contains("lawyer")
        || c.contains("attorney")
        || c.contains("accountant")
        || c.contains("insurance")
        || c.contains("real_estate")
        || c.contains("plumber")
        || c.contains("contractor")
    {
        return None;
    }
    if c.contains("university") || c.contains("college") {
        return Some(Layer::Campus);
    }
    // Keep Overture airports down to `conf >= 0.45` (matching Nov/Dec baseline coverage for
    // regional airports worldwide); query-time `canon_airport_adj` (-5.5) and `has_shard_canon_airport`
    // (-5.6) ensure canonical Wikidata airports always beat outlying Overture check-in/ticket pins.
    if c.contains("airport") {
        return (conf >= 0.45).then_some(Layer::Campus);
    }
    // Gate Overture transit/rail stations behind `conf >= 0.80` to filter out low-conf check-in spam.
    if c.contains("train_station")
        || c.contains("railway_station")
        || c.contains("metro_station")
        || c.contains("transit_station")
        || c.contains("subway")
    {
        return (conf >= 0.80).then_some(Layer::Landmark);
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
        || c.contains("castle")
        || c.contains("palace")
        || c.contains("cathedral")
        || c.contains("basilica")
        || c.contains("temple")
        || c.contains("shrine")
        || c.contains("mosque")
        || c.contains("abbey")
        || c.contains("synagogue")
        || c.contains("opera")
        || c.contains("observation")
        || c.contains("memorial")
        || c.contains("tower")
        || c.contains("attraction")
        || c.contains("beach")
        || c.contains("stadium")
        || c.contains("arena")
        || c.contains("convention")
        || c.contains("government")
        || c.contains("city_hall")
        || c.contains("town_hall")
        || c.contains("capitol")
        || c.contains("parliament")
        || c.contains("courthouse")
        || c.contains("embassy")
        || c.contains("consulate")
        || c.contains("civic_center")
        || c.contains("cultural_center")
        || c.contains("art_gallery")
        || c.contains("performing_arts")
        || c.contains("concert_hall")
        || c.contains("public_plaza")
        || c.contains("town_square")
        || c.contains("public_market")
        || c.contains("recreation_center")
        || c.contains("sports_complex")
        || c.contains("sports_center")
        || c.contains("sports_centre")
        || c.contains("sports_and_recreation")
        || c.contains("athletic_field")
        || c.contains("swimming_pool")
        || c.contains("kindergarten")
        || c.contains("preschool")
        || c.contains("botanical_garden")
        || c.contains("zoo")
        || c.contains("aquarium")
        || c.contains("gymnasium")
        || c.contains("bridge")
        || c.contains("lighthouse")
        || c.contains("pier")
        || c.contains("harbor")
        || c.contains("marina")
        || c.contains("fire_station")
        || c.contains("police")
        || c.contains("post_office")
        || c.contains("bus_station")
        || c.contains("light_rail")
        || c.contains("tram_station")
        || c.contains("ferry")
    {
        return Some(Layer::Landmark);
    }
    // Overture `historic_site` groups both iconic global towers/monuments (e.g. Sky Tower)
    // and apartment/condo complexes. Retain high-confidence iconic landmarks while excluding
    // residential complexes so landmark precision stays razor-sharp.
    if c.contains("historic_site") && conf >= 0.90 {
        let lower = name.to_lowercase();
        let is_residential_noise = [
            "apartment",
            "condo",
            "lofts",
            "co-op",
            "residenc",
            "apartamento",
            "condom",
            "housing",
            "living",
        ]
        .iter()
        .any(|bad| lower.contains(bad));
        if !is_residential_noise {
            let is_iconic_landmark = [
                "tower",
                "palace",
                "castle",
                "bridge",
                "fort",
                "gate",
                "memorial",
                "monument",
                "cathedral",
                "temple",
                "shrine",
                "abbey",
                "museum",
                "opera",
                "square",
                "plaza",
                "ruins",
                "pier",
                "lighthouse",
                "arch",
                "observatory",
                "pyramid",
                "pagoda",
                "basilica",
                "citadel",
                "statue",
                "wall",
                "monastery",
                "building",
                "parliament",
                "capitol",
                "hall",
                "amphitheat",
                "acropolis",
                "colosseum",
                "forum",
                "theater",
                "theatre",
                "rotunda",
                "baths",
                "mosque",
                "synagogue",
                "chateau",
                "schloss",
                "burg",
                "torre",
                "palacio",
                "castillo",
                "ponte",
                "pont",
                "turm",
                "塔",
                "城",
                "宮",
                "寺",
                "神社",
                "橋",
                "館",
            ]
            .iter()
            .any(|kw| lower.contains(kw));
            if is_iconic_landmark {
                return Some(Layer::Landmark);
            }
        }
    }
    if conf >= 0.55
        && (c.contains("clinic")
            || c.contains("urgent_care")
            || c.contains("adult_care")
            || c.contains("home_health")
            || c.contains("residential_care")
            || c.contains("community_center"))
    {
        return Some(Layer::Venue);
    }
    if conf >= 0.55 && (c.contains("health_care") || c.contains("healthcare")) {
        // Keep institutional clinics/centers/practices while filtering solo 2-word doctor names
        // (`"Rachel Goldstein"`, `"Sarah Johnson"`) that cause person-name false positives.
        let lower = name.to_lowercase();
        let wc = lower.split_whitespace().count();
        let is_institutional = wc >= 3
            || [
                "clinic", "center", "centre", "health", "medical", "hospital", "care", "dental",
                "pharmacy", "group", "associates", "institute", "therapy", "wellness", "lab",
                "diagnostic", "surgery", "family", "pediatric", "orthoped", "cardio", "imaging",
                "optometr", "rehab", "hospice", "chiropract", "urgent", "practice", "services",
                "clinica", "centro", "salud", "sante", "klinik", "praxis",
            ]
            .iter()
            .any(|kw| lower.contains(kw));
        if is_institutional {
            return Some(Layer::Venue);
        }
    }
    if conf >= 0.85
        && (c.contains("hotel")
            || c.contains("resort")
            || (c.contains("lodging") && (has_brand || name.to_ascii_lowercase().contains("hilton") || name.to_ascii_lowercase().contains("marriott") || name.to_ascii_lowercase().contains("hyatt") || name.to_ascii_lowercase().contains("doubletree") || name.to_ascii_lowercase().contains("hampton")))
            || c.contains("shopping_center")
            || c.contains("mall")
            || c.contains("theater")
            || c.contains("theatre")
            || c.contains("cinema")
            || c.contains("music_venue")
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
    // Major everyday chain & retail venues (`grocery_store`, `specialty_foods_store`,
    // `convenience_store`, `fast_food_restaurant`, `department_store`, etc.) kept at high
    // confidence (or >= 0.80 when explicitly carrying an Overture `brand`) to avoid mom-and-pop
    // clutter while covering Tesco, Carrefour, McDonald's, Subway, 7-Eleven, Trader Joe's, Target.
    let chain_conf = if has_brand { 0.80 } else { 0.88 };
    if conf >= chain_conf
        && (c.contains("grocery_store")
            || c.contains("specialty_foods_store")
            || c.contains("convenience_store")
            || c.contains("fast_food_restaurant")
            || c.contains("burger_restaurant")
            || c.contains("sandwich_shop")
            || c.contains("department_store")
            || c.contains("discount_store")
            || c.contains("hypermarket")
            || c.contains("wholesale_store")
            || c.contains("bookstore")
            || c.contains("hardware_store")
            || c.contains("electronics_store"))
    {
        return Some(Layer::Venue);
    }
    if has_brand
        && conf >= 0.90
        && (c.contains("clothing_store")
            || c.contains("home_goods")
            || c.contains("furniture_store")
            || c.contains("sporting_goods")
            || c.contains("bakery")
            || c.contains("pizza_restaurant")
            || c.contains("bank"))
    {
        return Some(Layer::Venue);
    }
    // Verified high-confidence eating/drinking & local food/market venues (restaurants, bars,
    // bakeries, pizzerias, delis, butchers, food trucks) — zero solo-practitioner noise!
    let dining_conf = if has_brand { 0.78 } else { 0.85 };
    if conf >= dining_conf
        && (c.contains("restaurant")
            || c.contains("_bar")
            || c == "bar"
            || c.contains("pub")
            || c.contains("bistro")
            || c.contains("diner")
            || c.contains("bakery")
            || c.contains("pizza")
            || c.contains("deli")
            || c.contains("food_truck")
            || c.contains("food_stand")
            || c.contains("ice_cream")
            || c.contains("dessert")
            || c.contains("butcher")
            || c.contains("meat_shop")
            || c.contains("fish_market")
            || c.contains("farmers_market")
            || c.contains("brewery")
            || c.contains("winery")
            || c.contains("tea_house")
            || c.contains("juice_bar")
            || c.contains("donut")
            || c.contains("bagel")
            || c.contains("ramen")
            || c.contains("sushi")
            || c.contains("taco")
            || c.contains("bbq")
            || c.contains("steakhouse")
            || c.contains("seafood")
            || c.contains("tapas")
            || c.contains("noodle")
            || c.contains("cater")
            || c.contains("grill")
            || c.contains("eatery")
            || c.contains("tavern")
            || c.contains("patisserie")
            || c.contains("gelato"))
    {
        return Some(Layer::Venue);
    }
    None
}

fn country_extra_aliases(iso2: &str) -> &'static [&'static str] {
    match iso2.to_ascii_uppercase().as_str() {
        "GB" => &["uk", "united kingdom", "great britain", "britain", "gbr"],
        "US" => &["usa", "united states", "united states of america"],
        "DE" => &["germany", "deutschland", "deu"],
        "FR" => &["france", "fra"],
        "JP" => &["japan", "日本", "jpn"],
        "CN" => &["china", "中国", "chn"],
        "KR" => &["south korea", "korea", "대한민국", "한국", "kor"],
        "ES" => &["spain", "espana", "esp"],
        "IT" => &["italy", "italia", "ita"],
        "NL" => &["netherlands", "holland", "nederland", "nld"],
        "CH" => &["switzerland", "schweiz", "suisse", "svizzera", "che"],
        "AT" => &["austria", "osterreich", "aut"],
        "BR" => &["brazil", "brasil", "bra"],
        "MX" => &["mexico", "mex"],
        "CA" => &["canada", "can"],
        "AU" => &["australia", "aus"],
        "NZ" => &["new zealand", "nzl"],
        "RU" => &["russia", "россия", "rus"],
        "IN" => &["india", "ind"],
        "AE" => &["uae", "united arab emirates"],
        "ZA" => &["south africa", "zaf"],
        _ => &[],
    }
}
