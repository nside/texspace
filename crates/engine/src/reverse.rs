use std::collections::HashMap;
use std::time::Instant;

use anyhow::Result;
use geo::{Contains, Coord, Geometry, LineString, Point};
use serde::{Deserialize, Serialize};
use texspace_index::{EntityRecord, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::haversine_meters;

#[derive(Clone, Debug)]
pub struct ReverseOptions {
    pub limit: usize,
    pub max_radius_m: f64,
}

impl Default for ReverseOptions {
    fn default() -> Self {
        Self {
            limit: 5,
            max_radius_m: 2_500.0,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReverseHierarchy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub neighbourhood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macrohood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postalcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub county: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReverseResult {
    pub entity_id: i64,
    pub source: Source,
    pub layer: Layer,
    pub source_id: String,
    pub name: String,
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub distance_m: f64,
    pub confidence: f64,
    /// `"parcel"`, `"address"`, `"poi"`, `"street"`, `"postalcode"`, `"locality"`, or `"region"`.
    pub match_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub housenumber: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parcel_geometry: Option<serde_json::Value>,
    pub hierarchy: ReverseHierarchy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReverseResponse {
    pub lat: f64,
    pub lon: f64,
    pub results: Vec<ReverseResult>,
    pub total_ms: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routed_shards: Vec<String>,
}

/// 4-tier sub-millisecond reverse geocoder:
///   1. Exact WKB point-in-polygon match in `parcels.db` (APN + polygon + situs address)
///   2. Nearest exact address point in `addresses` (via nearby streets' primary-key seeks)
///   3. Nearby named POIs (`Campus`/`Landmark`/`Venue`) & nearest street centerline
///   4. Enclosing WOF admin hierarchy (`Neighbourhood` / `Macrohood` / `PostalCode` / `Locality` / `Region` / `Country`)
pub fn execute_reverse(
    reader: &IndexReader,
    lat: f64,
    lon: f64,
    opts: &ReverseOptions,
) -> Result<ReverseResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let max_radius_m = if opts.max_radius_m <= 0.0 {
        2_500.0
    } else {
        opts.max_radius_m
    };

    // 1. Resolve enclosing WOF admin hierarchy via point-in-polygon on nearby admin entities.
    let (mut hierarchy, fallback_admin) = resolve_admin_hierarchy(reader, lat, lon)?;

    let mut candidates: Vec<(u8, f64, ReverseResult)> = Vec::new(); // (tier_priority_asc, dist_m, res)

    // 2. Tier 1: Exact Parcel Polygon Point-in-Polygon (`parcels.db`).
    // Use a tight ~65m bbox first so dense urban blocks never hit `LIMIT` south of the query point.
    let mut nearby_parcels = reader.lookup_parcels_near(lat, lon, 0.0006, 0.0008, 250)?;
    if nearby_parcels.is_empty() {
        nearby_parcels = reader.lookup_parcels_near(lat, lon, 0.0020, 0.0025, 250)?;
    }
    if !nearby_parcels.is_empty() {
        // Resolve street names for any parcels with street_entity_id in one batch.
        let sids: Vec<i64> = nearby_parcels
            .iter()
            .filter_map(|p| p.street_entity_id)
            .collect();
        let street_names: HashMap<i64, String> = if !sids.is_empty() {
            reader
                .fetch_entities_by_ids(&sids)?
                .into_iter()
                .map(|e| (e.entity_id, e.name))
                .collect()
        } else {
            HashMap::new()
        };

        for p in &nearby_parcels {
            let contains = geom_contains_point(p.geometry.as_ref(), lat, lon);
            let dist_m = if contains {
                0.0
            } else {
                haversine_meters(lat, lon, p.lat, p.lon)
            };
            if !contains && dist_m > 45.0 {
                continue;
            }
            if hierarchy.postalcode.is_none() && !p.postcode.is_empty() {
                hierarchy.postalcode = Some(p.postcode.clone());
            }
            let st_name = p
                .street_entity_id
                .and_then(|sid| street_names.get(&sid))
                .map(|s| s.as_str());
            let name = match (p.from_number.as_str(), st_name) {
                (hn, Some(st)) if !hn.is_empty() => format!("{hn} {st}"),
                (_, Some(st)) => format!("{st} (APN {})", p.apn_display),
                _ => format!("Parcel {}", p.apn_display),
            };
            let label = format_reverse_label(&name, &hierarchy);
            let parcel_geometry = p
                .geometry
                .as_ref()
                .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
            let tier = if contains { 0 } else { 2 };
            let conf = if contains {
                0.99
            } else {
                (0.92 - dist_m / 200.0).clamp(0.70, 0.92)
            };
            candidates.push((
                tier,
                dist_m,
                ReverseResult {
                    entity_id: p.street_entity_id.unwrap_or(0),
                    source: Source::Parcels,
                    layer: Layer::Parcel,
                    source_id: format!("parcel:{}:{}", p.parcel_id, p.apn_display),
                    name,
                    label,
                    lat: p.lat,
                    lon: p.lon,
                    distance_m: (dist_m * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    match_type: "parcel".to_string(),
                    housenumber: if p.from_number.is_empty() {
                        None
                    } else {
                        Some(p.from_number.clone())
                    },
                    apn: Some(p.apn_display.clone()),
                    parcel_geometry,
                    hierarchy: hierarchy.clone(),
                },
            ));
        }
    }

    // 3. Tier 2 & 3: Nearby Streets -> Exact Addresses (via PRIMARY KEY) + Nearest Street Polyline.
    // Query a tight ~280m bbox first so dense urban grids don't truncate streets at `lat`, then widen if rural.
    let mut nearby_streets = reader.fetch_entities_by_layers_in_bbox(
        &[Layer::Street],
        lat - 0.0025,
        lon - (0.0025 / lat.to_radians().cos().abs().max(0.2)),
        lat + 0.0025,
        lon + (0.0025 / lat.to_radians().cos().abs().max(0.2)),
        350,
    )?;
    if nearby_streets.is_empty() {
        let dlat_st = (max_radius_m.min(1_500.0) / 111_132.0).max(0.006);
        let dlon_st = dlat_st / lat.to_radians().cos().abs().max(0.2);
        nearby_streets = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::Street],
            lat - dlat_st,
            lon - dlon_st,
            lat + dlat_st,
            lon + dlon_st,
            300,
        )?;
    }

    if !nearby_streets.is_empty() {
        let mut street_dists: Vec<(&EntityRecord, f64)> = nearby_streets
            .iter()
            .map(|e| {
                let d = point_to_entity_distance_m(lat, lon, e);
                (e, d)
            })
            .filter(|&(_, d)| d <= max_radius_m)
            .collect();
        street_dists.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));

        // Probe exact address points on the top 24 closest streets.
        let top_street_ids: Vec<i64> = street_dists
            .iter()
            .take(24)
            .map(|(e, _)| e.entity_id)
            .collect();
        let street_by_id: HashMap<i64, &EntityRecord> = street_dists
            .iter()
            .take(24)
            .map(|&(e, _)| (e.entity_id, e))
            .collect();

        let addrs = reader.fetch_addresses_for_streets(&top_street_ids, 250)?;
        let mut scored_addrs: Vec<(f64, i64, String, f64, f64, String)> = addrs
            .into_iter()
            .filter_map(|(sid, hn, ala, alo, pc)| {
                let d = haversine_meters(lat, lon, ala, alo);
                if d <= max_radius_m.min(350.0) {
                    Some((d, sid, hn, ala, alo, pc))
                } else {
                    None
                }
            })
            .collect();
        scored_addrs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));

        for (dist_m, sid, hn, ala, alo, pc) in scored_addrs.into_iter().take(limit * 2) {
            let Some(&st) = street_by_id.get(&sid) else {
                continue;
            };
            let mut h = hierarchy.clone();
            if h.postalcode.is_none() && !pc.is_empty() {
                h.postalcode = Some(pc);
            }
            let name = format!("{hn} {}", st.name);
            let label = format_reverse_label(&name, &h);
            let tier = if dist_m <= 60.0 { 1 } else { 3 };
            let conf = (0.97 - dist_m / 450.0).clamp(0.55, 0.97);
            candidates.push((
                tier,
                dist_m,
                ReverseResult {
                    entity_id: st.entity_id,
                    source: Source::OpenAddresses,
                    layer: Layer::Address,
                    source_id: format!("addr:{}:{}", st.entity_id, hn),
                    name,
                    label,
                    lat: ala,
                    lon: alo,
                    distance_m: (dist_m * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    match_type: "address".to_string(),
                    housenumber: Some(hn),
                    apn: None,
                    parcel_geometry: None,
                    hierarchy: h,
                },
            ));
        }

        // Add nearest street segments as Tier 4 fallbacks / additional results.
        for &(st, dist_m) in street_dists.iter().take(3) {
            let label = format_reverse_label(&st.name, &hierarchy);
            let conf = (0.82 - dist_m / 1500.0).clamp(0.35, 0.82);
            candidates.push((
                4,
                dist_m,
                ReverseResult {
                    entity_id: st.entity_id,
                    source: st.source,
                    layer: Layer::Street,
                    source_id: st.source_id.clone(),
                    name: st.name.clone(),
                    label,
                    lat: st.lat,
                    lon: st.lon,
                    distance_m: (dist_m * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    match_type: "street".to_string(),
                    housenumber: None,
                    apn: None,
                    parcel_geometry: None,
                    hierarchy: hierarchy.clone(),
                },
            ));
        }
    }

    // 4. Nearby Named POIs (`Campus`, `Landmark`, `Venue` within 120m).
    let dlat_poi = 0.0022;
    let dlon_poi = dlat_poi / lat.to_radians().cos().abs().max(0.2);
    let nearby_pois = reader.fetch_local_entities_in_bbox(
        &[Layer::Campus, Layer::Landmark, Layer::Venue],
        lat - dlat_poi,
        lon - dlon_poi,
        lat + dlat_poi,
        lon + dlon_poi,
        40,
    )?;
    for poi in nearby_pois {
        let dist_m = haversine_meters(lat, lon, poi.lat, poi.lon);
        if dist_m > 120.0 {
            continue;
        }
        let label = format_reverse_label(&poi.name, &hierarchy);
        let tier = if dist_m <= 40.0 { 2 } else { 3 };
        let conf = (0.90 - dist_m / 300.0).clamp(0.50, 0.90);
        candidates.push((
            tier,
            dist_m,
            ReverseResult {
                entity_id: poi.entity_id,
                source: poi.source,
                layer: poi.layer,
                source_id: poi.source_id,
                name: poi.name,
                label,
                lat: poi.lat,
                lon: poi.lon,
                distance_m: (dist_m * 10.0).round() / 10.0,
                confidence: (conf * 1000.0).round() / 1000.0,
                match_type: "poi".to_string(),
                housenumber: None,
                apn: None,
                parcel_geometry: None,
                hierarchy: hierarchy.clone(),
            },
        ));
    }

    // 5. Enclosing Admin Fallback (when coordinate is in a park/ocean/rural area or limit > hits).
    if let Some(admin) = fallback_admin {
        let dist_m = haversine_meters(lat, lon, admin.lat, admin.lon);
        let label = format_reverse_label(&admin.name, &hierarchy);
        let mt = match admin.layer {
            Layer::PostalCode => "postalcode",
            Layer::Locality | Layer::Neighbourhood | Layer::Macrohood => "locality",
            _ => "region",
        };
        candidates.push((
            5,
            dist_m,
            ReverseResult {
                entity_id: admin.entity_id,
                source: admin.source,
                layer: admin.layer,
                source_id: admin.source_id,
                name: admin.name,
                label,
                lat: admin.lat,
                lon: admin.lon,
                distance_m: (dist_m * 10.0).round() / 10.0,
                confidence: 0.55,
                match_type: mt.to_string(),
                housenumber: None,
                apn: None,
                parcel_geometry: None,
                hierarchy: hierarchy.clone(),
            },
        ));
    }

    candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut results = Vec::with_capacity(limit);
    for (_, _, cand) in candidates {
        let dup = results.iter().any(|existing: &ReverseResult| {
            existing.source_id == cand.source_id
                || (existing.name.eq_ignore_ascii_case(&cand.name)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 50.0)
        });
        if !dup {
            results.push(cand);
            if results.len() >= limit {
                break;
            }
        }
    }

    Ok(ReverseResponse {
        lat,
        lon,
        results,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        routed_shards: Vec::new(),
    })
}

/// Convert a `ReverseResponse` into a Pelias-compatible `/v1/reverse` GeoJSON FeatureCollection.
pub fn to_pelias_reverse_geojson(resp: &ReverseResponse) -> serde_json::Value {
    let features: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            let mut props = serde_json::json!({
                "id": r.source_id,
                "gid": format!("{}:{}:{}", r.source.as_str(), r.layer.as_str(), r.source_id),
                "layer": r.layer.as_str(),
                "source": r.source.as_str(),
                "name": r.name,
                "label": r.label,
                "confidence": r.confidence,
                "distance": ((r.distance_m / 1000.0) * 10000.0).round() / 10000.0,
                "distance_m": r.distance_m,
                "match_type": r.match_type,
                "housenumber": r.housenumber,
                "apn": r.apn,
                "neighbourhood": r.hierarchy.neighbourhood,
                "locality": r.hierarchy.locality,
                "postalcode": r.hierarchy.postalcode,
                "county": r.hierarchy.county,
                "region": r.hierarchy.region,
                "country": r.hierarchy.country,
            });
            if let Some(pg) = &r.parcel_geometry {
                props["parcel_geometry"] = pg.clone();
            }
            serde_json::json!({
                "type": "Feature",
                "geometry": {
                    "type": "Point",
                    "coordinates": [r.lon, r.lat]
                },
                "properties": props
            })
        })
        .collect();

    serde_json::json!({
        "geocoding": {
            "version": "0.2",
            "engine": {
                "name": "texspace3",
                "version": "0.1.0"
            },
            "query": {
                "point.lat": resp.lat,
                "point.lon": resp.lon
            },
            "total_ms": resp.total_ms
        },
        "type": "FeatureCollection",
        "features": features
    })
}

/// Convert a `ReverseResponse` into a compact, token-efficient JSON object for AI agents.
pub fn to_compact_reverse_json(resp: &ReverseResponse) -> serde_json::Value {
    let results: Vec<serde_json::Value> = resp
        .results
        .iter()
        .map(|r| {
            let mut obj = serde_json::Map::new();
            obj.insert("label".into(), serde_json::json!(r.label));
            obj.insert("lat".into(), serde_json::json!((r.lat * 1e6).round() / 1e6));
            obj.insert("lon".into(), serde_json::json!((r.lon * 1e6).round() / 1e6));
            obj.insert("layer".into(), serde_json::json!(r.layer.as_str()));
            obj.insert("match_level".into(), serde_json::json!(r.match_type));
            obj.insert("distance_m".into(), serde_json::json!(r.distance_m));
            obj.insert("confidence".into(), serde_json::json!(r.confidence));
            if let Some(hn) = &r.housenumber {
                obj.insert("housenumber".into(), serde_json::json!(hn));
            }
            if let Some(apn) = &r.apn {
                obj.insert("apn".into(), serde_json::json!(apn));
            }
            obj.insert("hierarchy".into(), serde_json::json!(r.hierarchy));
            serde_json::Value::Object(obj)
        })
        .collect();
    serde_json::json!({
        "point": { "lat": resp.lat, "lon": resp.lon },
        "ms": (resp.total_ms * 100.0).round() / 100.0,
        "count": results.len(),
        "results": results,
    })
}

fn resolve_admin_hierarchy(
    reader: &IndexReader,
    lat: f64,
    lon: f64,
) -> Result<(ReverseHierarchy, Option<EntityRecord>)> {
    let mut h = ReverseHierarchy::default();
    let dlat = 0.28;
    let dlon = 0.32 / lat.to_radians().cos().abs().max(0.2);

    let admins = reader.fetch_entities_by_layers_in_bbox(
        &[
            Layer::Neighbourhood,
            Layer::Macrohood,
            Layer::PostalCode,
            Layer::Locality,
        ],
        lat - dlat,
        lon - dlon,
        lat + dlat,
        lon + dlon,
        120,
    )?;

    let mut best_by_layer: HashMap<Layer, (bool, f64, &EntityRecord)> = HashMap::new();
    for ent in &admins {
        let contains = geom_contains_point(ent.geometry.as_ref(), lat, lon);
        let dist = haversine_meters(lat, lon, ent.lat, ent.lon);
        // Accept exact PIP containment, or close centroid fallback for point-only WOF postalcodes/localities.
        let max_fallback_dist = match ent.layer {
            Layer::Neighbourhood => 1_800.0,
            Layer::Macrohood => 3_500.0,
            Layer::PostalCode => 6_000.0,
            Layer::Locality => 18_000.0,
            _ => 30_000.0,
        };
        if !contains && dist > max_fallback_dist {
            continue;
        }
        let replace = match best_by_layer.get(&ent.layer) {
            None => true,
            Some(&(prev_c, prev_d, _)) => (contains && !prev_c) || (contains == prev_c && dist < prev_d),
        };
        if replace {
            best_by_layer.insert(ent.layer, (contains, dist, ent));
        }
    }

    let mut parent_ids: Vec<i64> = Vec::new();
    let mut fallback_ent: Option<EntityRecord> = None;

    if let Some(&(_, _, e)) = best_by_layer.get(&Layer::Neighbourhood) {
        h.neighbourhood = Some(e.name.clone());
        parent_ids.extend_from_slice(&e.parents);
    }
    if let Some(&(_, _, e)) = best_by_layer.get(&Layer::Macrohood) {
        h.macrohood = Some(e.name.clone());
        parent_ids.extend_from_slice(&e.parents);
    }
    if let Some(&(_, _, e)) = best_by_layer.get(&Layer::PostalCode) {
        h.postalcode = Some(e.name.clone());
        parent_ids.extend_from_slice(&e.parents);
        fallback_ent = Some(e.clone());
    }
    if let Some(&(_, _, e)) = best_by_layer.get(&Layer::Locality) {
        h.locality = Some(e.name.clone());
        parent_ids.extend_from_slice(&e.parents);
        fallback_ent = Some(e.clone());
    }

    if !parent_ids.is_empty() {
        parent_ids.sort_unstable();
        parent_ids.dedup();
        let labels = reader.fetch_wof_labels(&parent_ids)?;
        for pid in parent_ids {
            if let Some(lbl) = labels.get(&pid) {
                match lbl.layer {
                    Layer::County if h.county.is_none() => h.county = Some(lbl.name.clone()),
                    Layer::Region if h.region.is_none() => {
                        h.region = Some(if !lbl.shortcode.is_empty() {
                            lbl.shortcode.clone()
                        } else {
                            lbl.name.clone()
                        });
                    }
                    Layer::Country if h.country.is_none() => {
                        h.country = Some(if !lbl.shortcode.is_empty() {
                            lbl.shortcode.clone()
                        } else {
                            lbl.name.clone()
                        });
                    }
                    Layer::Locality if h.locality.is_none() => h.locality = Some(lbl.name.clone()),
                    _ => {}
                }
            }
        }
    }

    // Rural fallback if no locality/postalcode matched nearby: find enclosing County/Region.
    if fallback_ent.is_none() {
        let wide = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::County, Layer::Region],
            lat - 4.0,
            lon - 4.0,
            lat + 4.0,
            lon + 4.0,
            40,
        )?;
        for ent in &wide {
            if geom_contains_point(ent.geometry.as_ref(), lat, lon) {
                match ent.layer {
                    Layer::County => {
                        h.county = Some(ent.name.clone());
                        fallback_ent = Some(ent.clone());
                    }
                    Layer::Region => {
                        h.region = Some(ent.name.clone());
                        if fallback_ent.is_none() {
                            fallback_ent = Some(ent.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    Ok((h, fallback_ent))
}

fn format_reverse_label(base: &str, h: &ReverseHierarchy) -> String {
    let mut parts = vec![base.to_string()];
    for opt in [&h.locality, &h.region, &h.postalcode] {
        if let Some(val) = opt {
            if !val.is_empty() && !parts.iter().any(|p| p.eq_ignore_ascii_case(val)) {
                parts.push(val.clone());
            }
        }
    }
    parts.join(", ")
}

fn geom_contains_point(geom: Option<&Geometry<f64>>, lat: f64, lon: f64) -> bool {
    let pt = Point::new(lon, lat);
    match geom {
        Some(Geometry::Polygon(poly)) => poly.contains(&pt),
        Some(Geometry::MultiPolygon(mp)) => mp.contains(&pt),
        _ => false,
    }
}

fn point_to_entity_distance_m(lat: f64, lon: f64, ent: &EntityRecord) -> f64 {
    match &ent.geometry {
        Some(Geometry::LineString(ls)) => point_to_linestring_dist_m(lat, lon, ls),
        Some(Geometry::MultiLineString(mls)) => mls
            .0
            .iter()
            .map(|ls| point_to_linestring_dist_m(lat, lon, ls))
            .fold(f64::INFINITY, f64::min),
        _ => haversine_meters(lat, lon, ent.lat, ent.lon),
    }
}

fn point_to_linestring_dist_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    if ls.0.len() < 2 {
        return ls
            .0
            .first()
            .map(|c| haversine_meters(lat, lon, c.y, c.x))
            .unwrap_or(f64::INFINITY);
    }
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let a: Coord<f64> = w[0];
        let b: Coord<f64> = w[1];
        let dx = (b.x - a.x) * cos_lat;
        let dy = b.y - a.y;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a.x) * cos_lat * dx + (lat - a.y) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = haversine_meters(lat, lon, a.y + t * (b.y - a.y), a.x + t * (b.x - a.x));
        if d < best {
            best = d;
        }
    }
    best
}
