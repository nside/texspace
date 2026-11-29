use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use geo::{Centroid, Geometry, Point};
use geojson::GeoJson;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_text::{is_junk_attribute, normalize_attribute};
use tracing::info;

use crate::{Layer, RawEntity, Source};

/// Read active Who's On First administrative boundaries & postalcodes from a WOF SQLite DB.
/// Strict source ownership: WOF owns all admin layers (country -> microhood, campus, postalcode).
pub fn read_wof_sqlite(path: &Path) -> Result<Vec<RawEntity>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening WOF SQLite {}", path.display()))?;

    // Preload filtered names (eng/haw preferred & variant, plus spa names >= 4 chars so short
    // Spanish words like "Ave" for "Birds" don't collide with English street suffixes).
    let mut names_by_id: HashMap<i64, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, name FROM names
             WHERE (language IN ('eng', 'haw') OR (language = 'spa' AND LENGTH(name) >= 5))
               AND privateuse IN ('preferred', 'variant')
               AND name IS NOT NULL AND name != ''",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, nm) = row?;
            names_by_id.entry(id).or_default().push(nm);
        }
    }

    let mut entities = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT s.id, s.name, s.placetype, s.latitude, s.longitude, g.body
         FROM spr s
         JOIN geojson g ON s.id = g.id
         WHERE COALESCE(s.is_deprecated, 0) = 0
           AND COALESCE(s.is_ceased, 0) = 0
           AND COALESCE(s.is_superseded, 0) = 0
           AND COALESCE(g.is_alt, 0) = 0",
    )?;

    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<f64>>(3)?,
            r.get::<_, Option<f64>>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;

    for row in rows {
        let (wof_id, name_opt, pt_opt, spr_lat, spr_lon, body) = row?;
        let Some(name) = name_opt.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let Some(layer) = pt_opt.as_deref().and_then(placetype_to_layer) else {
            continue;
        };

        let doc: Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let props = doc.get("properties").and_then(Value::as_object);

        // Parse GeoJSON geometry into geo::Geometry<f64>.
        let geometry = parse_wof_geometry(&doc, spr_lat, spr_lon);
        let Some(geometry) = geometry else {
            continue;
        };

        // Determine representative lat/lon (prefer spr centroid, fallback to geometry centroid).
        let (lat, lon) = match (spr_lat, spr_lon) {
            (Some(la), Some(lo)) if is_valid_lat_lon(la, lo) => (la, lo),
            _ => match geometry.centroid() {
                Some(c) if is_valid_lat_lon(c.y(), c.x()) => (c.y(), c.x()),
                _ => continue,
            },
        };

        // Gather clean, deduplicated normalized attributes:
        //  1. Primary spr.name
        //  2. Filtered WOF `names` (eng/haw/spa preferred & variant)
        //  3. `wof:shortcode` and `abrv:eng_x_preferred` (e.g. CA, HI, SF)
        let mut attr_set: HashSet<String> = HashSet::new();
        add_attr(&mut attr_set, &name);

        if let Some(extra_names) = names_by_id.get(&wof_id) {
            for nm in extra_names {
                // Skip overly long/historical-style phrases (e.g. "Kingdom of Hawaii")
                if nm.split_whitespace().count() <= 5 {
                    add_attr(&mut attr_set, nm);
                }
            }
        }

        if let Some(p) = props {
            if let Some(sc) = p.get("wof:shortcode").and_then(Value::as_str) {
                add_attr(&mut attr_set, sc);
            }
            if let Some(arr) = p.get("abrv:eng_x_preferred").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        add_attr(&mut attr_set, s);
                    }
                }
            }
            if let Some(arr) = p.get("name:eng_x_unknown").and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        if s.len() <= 4 {
                            add_attr(&mut attr_set, s);
                        }
                    }
                }
            }
            // Also index "San Mateo County" alongside "San Mateo" for counties so
            // queries with or without "County" match cleanly.
            if layer == Layer::County && !name.to_ascii_lowercase().contains("county") {
                add_attr(&mut attr_set, &format!("{name} County"));
            }
        }

        if attr_set.is_empty() {
            continue;
        }

        let popularity = extract_wof_popularity(props, layer);
        let parents = extract_wof_hierarchy(props, wof_id);
        let shortcode = extract_wof_shortcode(props, layer);

        let mut attributes: Vec<String> = attr_set.into_iter().collect();
        attributes.sort();

        entities.push(RawEntity {
            source: Source::Wof,
            layer,
            source_id: format!("wof:{wof_id}"),
            name,
            shortcode,
            lat,
            lon,
            popularity,
            attributes,
            parents,
            geometry,
            point_radius_m: layer.default_point_radius_m(),
        });
    }

    info!(count = entities.len(), "ingested WOF entities");
    Ok(entities)
}

fn placetype_to_layer(pt: &str) -> Option<Layer> {
    match pt {
        "country" => Some(Layer::Country),
        "region" => Some(Layer::Region),
        "county" => Some(Layer::County),
        "locality" | "localadmin" | "borough" => Some(Layer::Locality),
        "macrohood" => Some(Layer::Macrohood),
        "neighbourhood" => Some(Layer::Neighbourhood),
        "microhood" => Some(Layer::Microhood),
        "postalcode" => Some(Layer::PostalCode),
        "campus" => Some(Layer::Campus),
        _ => None,
    }
}

fn add_attr(set: &mut HashSet<String>, raw: &str) {
    let norm = normalize_attribute(raw);
    if !is_junk_attribute(&norm) {
        set.insert(norm);
    }
}

fn parse_wof_geometry(
    doc: &Value,
    spr_lat: Option<f64>,
    spr_lon: Option<f64>,
) -> Option<Geometry<f64>> {
    if let Some(geom_val) = doc.get("geometry") {
        if let Ok(gj_geom) = serde_json::from_value::<geojson::Geometry>(geom_val.clone()) {
            let gj = GeoJson::Geometry(gj_geom);
            if let Ok(geo_geom) = Geometry::<f64>::try_from(gj) {
                // Reject null-island Point(0,0)
                if let Geometry::Point(p) = &geo_geom {
                    if is_valid_lat_lon(p.y(), p.x()) {
                        return Some(geo_geom);
                    }
                } else {
                    return Some(geo_geom);
                }
            }
        }
    }
    match (spr_lat, spr_lon) {
        (Some(la), Some(lo)) if is_valid_lat_lon(la, lo) => Some(Geometry::Point(Point::new(lo, la))),
        _ => None,
    }
}

fn extract_wof_popularity(
    props: Option<&serde_json::Map<String, Value>>,
    layer: Layer,
) -> f64 {
    let pop = props
        .and_then(|p| {
            p.get("wof:population")
                .or_else(|| p.get("uscensus:population"))
                .or_else(|| p.get("gn:population"))
                .and_then(Value::as_f64)
        })
        .unwrap_or(0.0);

    if pop > 0.0 {
        return ((pop + 1.0).ln() / 18.0).clamp(0.05, 1.0);
    }

    if let Some(rank) = props
        .and_then(|p| p.get("wof:population_rank"))
        .and_then(Value::as_f64)
    {
        return (rank / 16.0).clamp(0.05, 1.0);
    }

    match layer {
        Layer::Country => 0.9,
        Layer::Region => 0.85,
        Layer::County => 0.55,
        Layer::Locality => 0.45,
        Layer::PostalCode => 0.40,
        Layer::Macrohood | Layer::Neighbourhood => 0.35,
        Layer::Microhood | Layer::Campus => 0.25,
        _ => 0.2,
    }
}

fn extract_wof_shortcode(
    props: Option<&serde_json::Map<String, Value>>,
    layer: Layer,
) -> String {
    let Some(p) = props else {
        return String::new();
    };
    if let Some(sc) = p.get("wof:shortcode").and_then(Value::as_str) {
        if !sc.trim().is_empty() {
            return sc.trim().to_ascii_uppercase();
        }
    }
    if let Some(arr) = p.get("abrv:eng_x_preferred").and_then(Value::as_array) {
        if let Some(s) = arr.first().and_then(Value::as_str) {
            if !s.trim().is_empty() && s.len() <= 4 {
                return s.trim().to_ascii_uppercase();
            }
        }
    }
    if layer == Layer::Country {
        if let Some(iso) = p.get("iso:country").and_then(Value::as_str) {
            if !iso.trim().is_empty() {
                return iso.trim().to_ascii_uppercase();
            }
        }
    }
    String::new()
}

fn extract_wof_hierarchy(
    props: Option<&serde_json::Map<String, Value>>,
    self_id: i64,
) -> Vec<i64> {
    let mut parents = Vec::new();
    let Some(arr) = props.and_then(|p| p.get("wof:hierarchy")).and_then(Value::as_array) else {
        return parents;
    };
    let Some(first) = arr.first().and_then(Value::as_object) else {
        return parents;
    };
    for key in ["locality_id", "county_id", "region_id", "country_id"] {
        if let Some(pid) = first.get(key).and_then(Value::as_i64) {
            if pid > 0 && pid != self_id {
                parents.push(pid);
            }
        }
    }
    parents
}
