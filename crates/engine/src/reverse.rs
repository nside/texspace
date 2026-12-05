use std::collections::HashMap;
use std::time::Instant;

use anyhow::Result;
use geo::{Contains, Coord, Geometry, LineString, Point};
use serde::{Deserialize, Serialize};
use texspace_index::{EntityRecord, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::cover::is_valid_lat_lon;
use texspace_spatial::haversine_meters;
use texspace_text::normalize_attribute;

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
    if !is_valid_lat_lon(lat, lon) {
        return Ok(ReverseResponse {
            lat,
            lon,
            results: Vec::new(),
            total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            routed_shards: Vec::new(),
        });
    }
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let max_radius_m = if opts.max_radius_m <= 0.0 {
        2_500.0
    } else {
        opts.max_radius_m
    };

    // 1. Resolve enclosing WOF admin hierarchy via point-in-polygon on nearby admin entities.
    let (hierarchy, fallback_admin) = resolve_admin_hierarchy(reader, lat, lon)?;

    let mut candidates: Vec<(u8, f64, ReverseResult)> = Vec::new(); // (tier_priority_asc, sort_dist_m, res)
    let mut containing_parcel_meta: Option<(f64, String, Option<serde_json::Value>)> = None;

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
            let centroid_dist_m = haversine_meters(lat, lon, p.lat, p.lon);
            if !contains && centroid_dist_m > 45.0 {
                continue;
            }
            let mut h = hierarchy.clone();
            if !p.postcode.is_empty() {
                h.postalcode = Some(p.postcode.clone());
            }
            let st_name = p
                .street_entity_id
                .and_then(|sid| street_names.get(&sid))
                .map(|s| s.as_str());
            let has_situs = !p.from_number.is_empty() && st_name.is_some();
            let name = match (p.from_number.as_str(), st_name) {
                (hn, Some(st)) if !hn.is_empty() => format!("{hn} {st}"),
                (_, Some(st)) => format!("{st} (APN {})", p.apn_display),
                _ => format!("Parcel {}", p.apn_display),
            };
            let label = format_reverse_label(&name, &h);
            let parcel_geometry = p
                .geometry
                .as_ref()
                .and_then(|g| serde_json::to_value(geojson::Geometry::from(g)).ok());
            if contains
                && containing_parcel_meta
                    .as_ref()
                    .is_none_or(|(prev_d, _, _)| centroid_dist_m < *prev_d)
            {
                containing_parcel_meta = Some((
                    centroid_dist_m,
                    p.apn_display.clone(),
                    parcel_geometry.clone(),
                ));
            }
            // Compact addressed parcels compete on Tier 1 with exact rooftop addresses; bare
            // `Parcel <APN>` polygons (or large campus/mall parcels whose centroid is far from
            // the click) sit on Tier 2 so exact rooftop addresses/POIs inside the parcel win
            // while inheriting the parcel's APN and polygon geometry.
            let (tier, sort_dist_m) = if has_situs && contains && centroid_dist_m <= 25.0 {
                (1u8, centroid_dist_m * 0.75)
            } else if has_situs && centroid_dist_m <= 60.0 {
                (1u8, centroid_dist_m)
            } else {
                (2u8, centroid_dist_m)
            };
            let reported_dist_m = if contains { 0.0 } else { centroid_dist_m };
            let conf = if contains {
                0.99
            } else {
                (0.92 - centroid_dist_m / 200.0).clamp(0.70, 0.92)
            };
            candidates.push((
                tier,
                sort_dist_m,
                ReverseResult {
                    entity_id: p.street_entity_id.unwrap_or(0),
                    source: Source::Parcels,
                    layer: Layer::Parcel,
                    source_id: format!("parcel:{}:{}", p.parcel_id, p.apn_display),
                    name,
                    label,
                    lat: p.lat,
                    lon: p.lon,
                    distance_m: (reported_dist_m * 10.0).round() / 10.0,
                    confidence: (conf * 1000.0).round() / 1000.0,
                    match_type: "parcel".to_string(),
                    housenumber: if p.from_number.is_empty() {
                        None
                    } else {
                        Some(p.from_number.clone())
                    },
                    apn: Some(p.apn_display.clone()),
                    parcel_geometry,
                    hierarchy: h,
                },
            ));
        }
    }

    // 3. Tier 2 & 3: Nearby Streets -> Exact Addresses (via PRIMARY KEY) + Nearest Street Polyline.
    // Query a ~670m bbox first so long streets (whose centroid is 300-600m away) are never missed,
    // then widen to ~1.7km if no close street is found in suburban/rural areas.
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut nearby_streets = reader.fetch_entities_by_layers_in_bbox(
        &[Layer::Street],
        lat - 0.006,
        lon - (0.006 / cos_lat),
        lat + 0.006,
        lon + (0.006 / cos_lat),
        1000,
    )?;
    let has_close_street = nearby_streets
        .iter()
        .any(|e| point_to_entity_distance_m(lat, lon, e) <= 150.0);
    if !has_close_street {
        let dlat_st = (max_radius_m.min(2_000.0) / 111_132.0).max(0.015);
        let dlon_st = dlat_st / cos_lat;
        nearby_streets = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::Street],
            lat - dlat_st,
            lon - dlon_st,
            lat + dlat_st,
            lon + dlon_st,
            1000,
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

        // Probe exact address points on the top 24 closest streets within the click radius bbox
        // so long streets with thousands of house numbers never truncate nearby houses alphabetically.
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

        let addr_radius_m = max_radius_m.min(350.0);
        let dlat_addr = (addr_radius_m / 111_132.0) + 0.0005;
        let dlon_addr = dlat_addr / cos_lat;
        let addrs = reader.fetch_addresses_for_streets_in_bbox(
            &top_street_ids,
            lat - dlat_addr,
            lon - dlon_addr,
            lat + dlat_addr,
            lon + dlon_addr,
            500,
        )?;
        let mut scored_addrs: Vec<(f64, i64, String, f64, f64, String)> = addrs
            .into_iter()
            .filter_map(|(sid, hn, ala, alo, pc)| {
                let d = haversine_meters(lat, lon, ala, alo);
                if d <= addr_radius_m {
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
            if !pc.is_empty() {
                h.postalcode = Some(pc);
            }
            let name = format!("{hn} {}", st.name);
            let label = format_reverse_label(&name, &h);
            let tier = if dist_m <= 60.0 { 1 } else { 3 };
            let conf = (0.97 - dist_m / 450.0).clamp(0.55, 0.97);
            let (apn, parcel_geometry) = if dist_m <= 60.0 {
                containing_parcel_meta
                    .as_ref()
                    .map(|(_, a, g)| (Some(a.clone()), g.clone()))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            };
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
                    apn,
                    parcel_geometry,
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
        120,
    )?;
    for poi in nearby_pois {
        let dist_m = haversine_meters(lat, lon, poi.lat, poi.lon);
        if dist_m > 120.0 {
            continue;
        }
        let label = format_reverse_label(&poi.name, &hierarchy);
        // Close POIs (<= 25m, e.g. stations/civic landmarks directly at the click) compete
        // on Tier 1 with a small +3m preference for exact rooftop addresses at equal distance.
        let tier = if dist_m <= 25.0 {
            1
        } else if dist_m <= 60.0 {
            2
        } else {
            3
        };
        let sort_dist_m = if tier == 1 { dist_m + 3.0 } else { dist_m };
        let conf = (0.90 - dist_m / 300.0).clamp(0.50, 0.90);
        candidates.push((
            tier,
            sort_dist_m,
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
                "macrohood": r.hierarchy.macrohood,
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
                "name": "texspace",
                "version": env!("CARGO_PKG_VERSION")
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

/// Maximum distance outside an admin polygon's exterior ring still tolerated as a coastal /
/// simplified-boundary sliver fallback (prevents polygons provably excluding the query point,
/// like `Daly City` 1.5 km south of SF or `Chinatown` 800 m north of Downing Street, from winning
/// centroid-distance fallback).
const POLYGON_BORDER_TOLERANCE_M: f64 = 120.0;

#[derive(Clone, Debug)]
struct AdminCandidate {
    exact_pip: bool,
    border_sliver: bool,
    area_deg2: f64,
    dist_m: f64,
    ent: EntityRecord,
}

fn admin_candidate_better(cand: &AdminCandidate, prev: &AdminCandidate) -> bool {
    if cand.exact_pip != prev.exact_pip {
        return cand.exact_pip;
    }
    if cand.exact_pip {
        return (cand.area_deg2 < prev.area_deg2 * 0.999)
            || ((cand.area_deg2 - prev.area_deg2).abs() <= prev.area_deg2 * 0.001
                && cand.dist_m < prev.dist_m);
    }
    if cand.border_sliver != prev.border_sliver {
        return cand.border_sliver;
    }
    cand.dist_m < prev.dist_m
}

#[allow(clippy::too_many_arguments)]
fn lookup_containing_polygon(
    reader: &IndexReader,
    layer: Layer,
    min_lat: f64,
    min_lon: f64,
    max_lat: f64,
    max_lon: f64,
    limit: usize,
    lat: f64,
    lon: f64,
) -> Result<Option<(f64, EntityRecord)>> {
    let ents =
        reader.fetch_entities_by_layers_in_bbox(&[layer], min_lat, min_lon, max_lat, max_lon, limit)?;
    let mut best_exact: Option<(f64, EntityRecord)> = None;
    let mut best_sliver: Option<(f64, f64, EntityRecord)> = None;
    for ent in ents {
        let Some(geom) = ent.geometry.as_ref() else {
            continue;
        };
        if !geom_is_polygon(Some(geom)) {
            continue;
        }
        if geom_contains_point(Some(geom), lat, lon) {
            let area = geom_bbox_area_deg2(Some(geom));
            if best_exact.as_ref().is_none_or(|(pa, _)| area < *pa) {
                best_exact = Some((area, ent));
            }
        } else if best_exact.is_none() {
            let edge_m = point_to_polygon_boundary_m(lat, lon, geom);
            if edge_m <= POLYGON_BORDER_TOLERANCE_M {
                let area = geom_bbox_area_deg2(Some(geom));
                if best_sliver
                    .as_ref()
                    .is_none_or(|(pd, pa, _)| edge_m < *pd - 1.0 || ((edge_m - *pd).abs() <= 1.0 && area < *pa))
                {
                    best_sliver = Some((edge_m, area, ent));
                }
            }
        }
    }
    if best_exact.is_some() {
        Ok(best_exact)
    } else {
        Ok(best_sliver.map(|(_, area, ent)| (area, ent)))
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_admin_layer(
    reader: &IndexReader,
    layer: Layer,
    rings: &[(f64, usize)],
    early_stop_pt_m: f64,
    max_fallback_dist: f64,
    strict_polygon_exclusion: bool,
    lat: f64,
    lon: f64,
    cos_lat: f64,
    collect_fallbacks: bool,
) -> Result<(Option<AdminCandidate>, Vec<AdminCandidate>)> {
    let mut best: Option<AdminCandidate> = None;
    let mut fallbacks: Vec<AdminCandidate> = Vec::new();

    for &(dlat, lim) in rings {
        let dlon = dlat / cos_lat;
        let ents = reader.fetch_entities_by_layers_in_bbox(
            &[layer],
            lat - dlat,
            lon - dlon,
            lat + dlat,
            lon + dlon,
            lim,
        )?;
        for ent in ents {
            let has_poly = geom_is_polygon(ent.geometry.as_ref());
            let contains = has_poly && geom_contains_point(ent.geometry.as_ref(), lat, lon);
            let centroid_dist = haversine_meters(lat, lon, ent.lat, ent.lon);
            let (border_sliver, effective_dist) = if contains {
                (false, centroid_dist)
            } else if strict_polygon_exclusion && has_poly {
                // Reject polygon entities whose boundary provably excludes `(lat, lon)` beyond
                // the tiny coastal/simplification tolerance.
                let edge_m = ent
                    .geometry
                    .as_ref()
                    .map(|g| point_to_polygon_boundary_m(lat, lon, g))
                    .unwrap_or(f64::INFINITY);
                if edge_m > POLYGON_BORDER_TOLERANCE_M {
                    continue;
                }
                (true, edge_m)
            } else {
                if centroid_dist > max_fallback_dist {
                    continue;
                }
                (false, centroid_dist)
            };

            let area_deg2 = if contains {
                geom_bbox_area_deg2(ent.geometry.as_ref())
            } else {
                f64::INFINITY
            };
            let cand = AdminCandidate {
                exact_pip: contains,
                border_sliver,
                area_deg2,
                dist_m: effective_dist,
                ent,
            };
            if collect_fallbacks
                && !cand.exact_pip
                && !fallbacks.iter().any(|f| f.ent.entity_id == cand.ent.entity_id)
            {
                fallbacks.push(cand.clone());
            }
            if best.as_ref().is_none_or(|prev| admin_candidate_better(&cand, prev)) {
                best = Some(cand);
            }
        }
        // Stop widening as soon as an exact polygon PIP match is found, or a very close
        // point-only postal code matched in the tight ring.
        if let Some(ref b) = best {
            if b.exact_pip || (early_stop_pt_m > 0.0 && b.dist_m <= early_stop_pt_m) {
                break;
            }
        }
    }

    Ok((best, fallbacks))
}

/// Promotes a point-only `Layer::Locality` to exact PIP when a compact enclosing `County` or
/// `Region` polygon has the exact same normalized name and contains that locality point (e.g.
/// consolidated city-counties / city-states like San Francisco, Toronto, Berlin, Hamburg, Dubai),
/// and filters cross-county point-only leakage (e.g. San Mateo County's `Broadmoor` leaking into
/// San Francisco) when `county_pip` is known.
fn refine_locality_with_enclosing_admin(
    best_loc: Option<AdminCandidate>,
    fallbacks: &[AdminCandidate],
    county_pip: Option<&(f64, EntityRecord)>,
    region_pip: Option<&(f64, EntityRecord)>,
) -> Option<AdminCandidate> {
    if best_loc.as_ref().is_some_and(|b| b.exact_pip) {
        return best_loc;
    }

    // 1. Consolidated city-county (`County` polygon, area < 0.50 deg²) or city-state (`Region`
    //    polygon, area < 1.50 deg²) whose name exactly matches a point-only `Locality` inside it.
    let enclosing_candidates = [
        county_pip.filter(|(area, _)| *area < 0.50),
        region_pip.filter(|(area, _)| *area < 1.50),
    ];
    for (area, enc) in enclosing_candidates.into_iter().flatten() {
        let enc_norm = normalize_attribute(&enc.name);
        if enc_norm.is_empty() {
            continue;
        }
        if let Some(matched) = fallbacks.iter().find(|cand| {
            !cand.border_sliver
                && normalize_attribute(&cand.ent.name) == enc_norm
                && (geom_contains_point(enc.geometry.as_ref(), cand.ent.lat, cand.ent.lon)
                    || enc
                        .geometry
                        .as_ref()
                        .is_some_and(|g| point_to_polygon_boundary_m(cand.ent.lat, cand.ent.lon, g) <= 500.0))
        }) {
            return Some(AdminCandidate {
                exact_pip: true,
                border_sliver: false,
                area_deg2: *area,
                dist_m: matched.dist_m,
                ent: matched.ent.clone(),
            });
        }
    }

    // 2. Cross-county point-only locality guard: when an exact `County` polygon contains the query
    //    point, prefer point-only localities inside that county (or a major enclosing metropolis
    //    like `London` whose centroid sits in an adjacent central borough within 10 km) over small
    //    towns/CDPs across the county border.
    if let Some((_, cty)) = county_pip {
        let mut best_in_county: Option<&AdminCandidate> = None;
        for cand in fallbacks {
            let allowed = cand.border_sliver
                || geom_contains_point(cty.geometry.as_ref(), cand.ent.lat, cand.ent.lon)
                || (cand.ent.popularity >= 0.85 && cand.dist_m <= 10_000.0);
            if allowed
                && best_in_county
                    .as_ref()
                    .is_none_or(|prev| admin_candidate_better(cand, prev))
            {
                best_in_county = Some(cand);
            }
        }
        if let Some(in_cty) = best_in_county {
            return Some(in_cty.clone());
        }
    }

    best_loc
}

/// Fast boundary-respecting locality resolver shared by checkout autocomplete (`autocomplete.rs`)
/// so suggestions near city borders (e.g. southern San Francisco vs Daly City) agree with
/// `/v1/search`, `/v1/verify`, and `/v1/reverse`.
#[allow(dead_code)]
pub(crate) fn resolve_enclosing_locality_name(
    reader: &IndexReader,
    lat: f64,
    lon: f64,
) -> Result<Option<String>> {
    Ok(resolve_enclosing_locality_info(reader, lat, lon)?.map(|(name, _)| name))
}

/// Same boundary-respecting locality resolver returning `(name, popularity)` so unfocused
/// autocomplete can rank major-metro addresses ahead of tiny rural towns.
pub(crate) fn resolve_enclosing_locality_info(
    reader: &IndexReader,
    lat: f64,
    lon: f64,
) -> Result<Option<(String, f64)>> {
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let (best_loc, loc_fallbacks) = scan_admin_layer(
        reader,
        Layer::Locality,
        &[(0.02, 300), (0.10, 600), (0.45, 1200)],
        0.0,
        25_000.0,
        true,
        lat,
        lon,
        cos_lat,
        true,
    )?;
    if let Some(ref b) = best_loc {
        if b.exact_pip {
            return Ok(Some((b.ent.name.clone(), b.ent.popularity)));
        }
    }
    let dlat_c = 1.5;
    let dlon_c = dlat_c / cos_lat;
    let county_pip = lookup_containing_polygon(
        reader,
        Layer::County,
        lat - dlat_c,
        lon - dlon_c,
        lat + dlat_c,
        lon + dlon_c,
        250,
        lat,
        lon,
    )?;
    let mut refined =
        refine_locality_with_enclosing_admin(best_loc, &loc_fallbacks, county_pip.as_ref(), None);
    if !refined.as_ref().is_some_and(|b| b.exact_pip) {
        let region_pip = lookup_containing_polygon(
            reader,
            Layer::Region,
            -90.0,
            -180.0,
            90.0,
            180.0,
            200,
            lat,
            lon,
        )?;
        refined = refine_locality_with_enclosing_admin(
            refined,
            &loc_fallbacks,
            county_pip.as_ref(),
            region_pip.as_ref(),
        );
    }
    Ok(refined.and_then(|c| {
        if c.exact_pip || c.border_sliver || c.dist_m <= 15_000.0 {
            Some((c.ent.name, c.ent.popularity))
        } else {
            None
        }
    }))
}

pub(crate) fn resolve_admin_hierarchy(
    reader: &IndexReader,
    lat: f64,
    lon: f64,
) -> Result<(ReverseHierarchy, Option<EntityRecord>)> {
    let mut h = ReverseHierarchy::default();
    let cos_lat = lat.to_radians().cos().abs().max(0.2);

    // Query each admin layer in concentric rings (ultra-tight -> tight -> wide) so dense metros
    // (Tokyo postcodes, Taipei urban villages, Sydney suburbs, London/NYC boroughs) never suffer
    // southern-row LIMIT truncation before reaching the query point.
    #[allow(clippy::type_complexity)]
    let layer_specs: &[(Layer, &[(f64, usize)], f64, f64, bool)] = &[
        // (layer, &[(dlat, limit)], early_stop_point_dist_m, max_centroid_fallback_m, strict_polygon_exclusion)
        (Layer::Neighbourhood, &[(0.015, 250), (0.06, 500), (0.20, 1000)], 0.0, 1_200.0, true),
        (Layer::Macrohood, &[(0.02, 250), (0.08, 500), (0.25, 1000)], 0.0, 2_000.0, true),
        (Layer::PostalCode, &[(0.015, 300), (0.06, 600), (0.25, 1000)], 800.0, 5_000.0, false),
        (Layer::Locality, &[(0.02, 300), (0.10, 600), (0.45, 1200)], 0.0, 25_000.0, true),
    ];

    let mut best_by_layer: HashMap<Layer, AdminCandidate> = HashMap::new();
    let mut locality_fallbacks: Vec<AdminCandidate> = Vec::new();

    for &(layer, rings, early_stop_pt_m, max_fallback_dist, strict_poly) in layer_specs {
        let (best, fallbacks) = scan_admin_layer(
            reader,
            layer,
            rings,
            early_stop_pt_m,
            max_fallback_dist,
            strict_poly,
            lat,
            lon,
            cos_lat,
            layer == Layer::Locality,
        )?;
        if layer == Layer::Locality {
            locality_fallbacks = fallbacks;
        }
        if let Some(found) = best {
            best_by_layer.insert(layer, found);
        }
    }

    // When no `Layer::Locality` polygon directly matched PIP, resolve enclosing `County` / `Region`
    // polygons early so consolidated city-counties (`San Francisco`, `Toronto`) and city-states
    // (`Berlin`, `Dubai`) promote their matching `Locality` to exact PIP and prevent cross-border
    // towns (`Daly City`, `Broadmoor`, `Sausalito`) from hijacking addresses.
    let mut county_pip: Option<(f64, EntityRecord)> = None;
    let mut county_queried = false;
    let mut region_pip: Option<(f64, EntityRecord)> = None;
    let mut region_queried = false;

    if !best_by_layer
        .get(&Layer::Locality)
        .is_some_and(|b| b.exact_pip)
    {
        let dlat_c = 1.5;
        let dlon_c = dlat_c / cos_lat;
        county_pip = lookup_containing_polygon(
            reader,
            Layer::County,
            lat - dlat_c,
            lon - dlon_c,
            lat + dlat_c,
            lon + dlon_c,
            250,
            lat,
            lon,
        )?;
        county_queried = true;

        let cur = best_by_layer.remove(&Layer::Locality);
        let mut refined = refine_locality_with_enclosing_admin(
            cur,
            &locality_fallbacks,
            county_pip.as_ref(),
            None,
        );
        if !refined.as_ref().is_some_and(|b| b.exact_pip) {
            region_pip = lookup_containing_polygon(
                reader,
                Layer::Region,
                -90.0,
                -180.0,
                90.0,
                180.0,
                200,
                lat,
                lon,
            )?;
            region_queried = true;
            refined = refine_locality_with_enclosing_admin(
                refined,
                &locality_fallbacks,
                county_pip.as_ref(),
                region_pip.as_ref(),
            );
        }
        if let Some(r) = refined {
            if r.exact_pip || r.border_sliver || r.dist_m <= 15_000.0 {
                best_by_layer.insert(Layer::Locality, r);
            }
        }
    }

    let mut parent_ids: Vec<i64> = Vec::new();
    let mut fallback_ent: Option<EntityRecord> = None;

    let macrohood_is_pip = best_by_layer
        .get(&Layer::Macrohood)
        .map(|b| b.exact_pip)
        .unwrap_or(false);
    let locality_is_pip = best_by_layer
        .get(&Layer::Locality)
        .map(|b| b.exact_pip)
        .unwrap_or(false);

    // Only attach a point-only Neighbourhood or Macrohood when it is very close (<= 400m) or
    // matched an exact containing polygon (prevents nearby enclaves/points like Vatican City
    // 1.9km away in Roma or Covent Garden 900m north of Downing Street from hijacking labels).
    let has_locality = best_by_layer.contains_key(&Layer::Locality);
    if let Some(b) = best_by_layer.get(&Layer::Neighbourhood) {
        if b.exact_pip || b.border_sliver || b.dist_m <= 400.0 || !has_locality {
            h.neighbourhood = Some(b.ent.name.clone());
            parent_ids.extend_from_slice(&b.ent.parents);
        }
    }
    if let Some(b) = best_by_layer.get(&Layer::Macrohood) {
        if b.exact_pip || b.border_sliver || b.dist_m <= 400.0 || !has_locality {
            h.macrohood = Some(b.ent.name.clone());
            parent_ids.extend_from_slice(&b.ent.parents);
            if b.exact_pip {
                fallback_ent = Some(b.ent.clone());
            }
        }
    }
    if let Some(b) = best_by_layer.get(&Layer::PostalCode) {
        h.postalcode = Some(b.ent.name.clone());
        parent_ids.extend_from_slice(&b.ent.parents);
        if fallback_ent.is_none() {
            fallback_ent = Some(b.ent.clone());
        }
    }

    // Boundary-respecting Locality vs Macrohood rule:
    // If an exact polygon boundary matched at `Macrohood` (e.g. official suburbs in Australia/NZ)
    // and `Locality` only matched a point-only centroid, keep BOTH when the point is a prominent
    // enclosing metropolis (e.g. `Soho, London` where London pop >= 0.80), otherwise promote the
    // exact enclosing suburb polygon to `locality` so distant towns (`Wyong`, `Central Coast`)
    // never overwrite the real suburb.
    if macrohood_is_pip && !locality_is_pip {
        let keep_major_city = best_by_layer
            .get(&Layer::Locality)
            .is_some_and(|b| b.ent.popularity >= 0.80 && b.dist_m <= 15_000.0);
        if keep_major_city {
            if let Some(b) = best_by_layer.get(&Layer::Locality) {
                h.locality = Some(b.ent.name.clone());
                parent_ids.extend_from_slice(&b.ent.parents);
            }
        } else if let Some(m) = best_by_layer.get(&Layer::Macrohood) {
            h.locality = Some(m.ent.name.clone());
            fallback_ent = Some(m.ent.clone());
        }
    } else if let Some(b) = best_by_layer.get(&Layer::Locality) {
        h.locality = Some(b.ent.name.clone());
        parent_ids.extend_from_slice(&b.ent.parents);
        fallback_ent = Some(b.ent.clone());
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

    // Separate, dedicated PIP lookups for County, Region, and Country so large county counts
    // never starve Region rows, huge states (Queensland, New York, Texas, WA) whose centroids sit
    // >8° away always match PIP, and Overture shards without `wof_labels` still populate `country`.
    if !county_queried && (h.county.is_none() || (!locality_is_pip && !macrohood_is_pip)) {
        let dlat_c = 1.5;
        let dlon_c = dlat_c / cos_lat;
        county_pip = lookup_containing_polygon(
            reader,
            Layer::County,
            lat - dlat_c,
            lon - dlon_c,
            lat + dlat_c,
            lon + dlon_c,
            250,
            lat,
            lon,
        )?;
    }
    if let Some((_, ref c)) = county_pip {
        if h.county.is_none() {
            h.county = Some(c.name.clone());
        }
        if fallback_ent.is_none() {
            fallback_ent = Some(c.clone());
        }
    }

    if !region_queried && (h.region.is_none() || fallback_ent.is_none()) {
        region_pip = lookup_containing_polygon(
            reader,
            Layer::Region,
            -90.0,
            -180.0,
            90.0,
            180.0,
            200,
            lat,
            lon,
        )?;
    }
    if let Some((_, reg)) = region_pip {
        if h.region.is_none() {
            h.region = Some(reg.name.clone());
        }
        if fallback_ent.is_none() {
            fallback_ent = Some(reg);
        }
    }

    let mut country_area_deg2 = f64::INFINITY;
    if h.country.is_none() {
        if let Some((area, ctry)) =
            lookup_containing_polygon(reader, Layer::Country, -90.0, -180.0, 90.0, 180.0, 60, lat, lon)?
        {
            country_area_deg2 = area;
            h.country = Some(ctry.name);
        }
    }

    // City-state district polygon fallback (e.g. Singapore where Country bbox < 0.25 deg²):
    // if Locality only matched a distant point (>1.5 km, e.g. `Bukit Merah Estate`) while an exact
    // PIP County/district polygon matched (`Orchard`), prefer the exact PIP district + city-state
    // over the wrong distant point (never substitutes large countries like `United States`).
    if !locality_is_pip && !macrohood_is_pip && country_area_deg2 < 0.25 {
        let loc_too_far = best_by_layer
            .get(&Layer::Locality)
            .is_some_and(|b| b.dist_m > 1_500.0);
        if loc_too_far {
            if let Some((_, c)) = county_pip {
                h.macrohood = Some(c.name);
                if let Some(ref ctry) = h.country {
                    h.locality = Some(ctry.clone());
                } else {
                    h.locality = h.macrohood.clone();
                }
            }
        }
    }

    Ok((h, fallback_ent))
}

fn format_reverse_label(base: &str, h: &ReverseHierarchy) -> String {
    let mut parts = vec![base.to_string()];
    let base_lower = base.to_lowercase();
    let sub_local = h.macrohood.as_ref().or(h.neighbourhood.as_ref());
    for val in [sub_local, h.locality.as_ref(), h.region.as_ref(), h.postalcode.as_ref()]
        .into_iter()
        .flatten()
    {
        if !val.is_empty()
            && !base_lower.ends_with(&val.to_lowercase())
            && !parts.iter().any(|p| p.eq_ignore_ascii_case(val))
        {
            parts.push(val.clone());
        }
    }
    parts.join(", ")
}

fn geom_bbox_area_deg2(geom: Option<&Geometry<f64>>) -> f64 {
    use geo::BoundingRect;
    match geom {
        Some(g) => match g.bounding_rect() {
            Some(r) => (r.max().x - r.min().x).abs() * (r.max().y - r.min().y).abs(),
            None => f64::INFINITY,
        },
        None => f64::INFINITY,
    }
}

fn geom_is_polygon(geom: Option<&Geometry<f64>>) -> bool {
    matches!(geom, Some(Geometry::Polygon(_) | Geometry::MultiPolygon(_)))
}

fn geom_contains_point(geom: Option<&Geometry<f64>>, lat: f64, lon: f64) -> bool {
    let pt = Point::new(lon, lat);
    match geom {
        Some(Geometry::Polygon(poly)) => poly.contains(&pt),
        Some(Geometry::MultiPolygon(mp)) => mp.contains(&pt),
        _ => false,
    }
}

fn point_to_polygon_boundary_m(lat: f64, lon: f64, geom: &Geometry<f64>) -> f64 {
    use geo::BoundingRect;
    if let Some(rect) = geom.bounding_rect() {
        // Fast O(1) bbox reject (~220m margin) before scanning ring vertices.
        let cos_lat = lat.to_radians().cos().abs().max(0.2);
        let pad_lat = 0.002;
        let pad_lon = pad_lat / cos_lat;
        if lat < rect.min().y - pad_lat
            || lat > rect.max().y + pad_lat
            || lon < rect.min().x - pad_lon
            || lon > rect.max().x + pad_lon
        {
            return f64::INFINITY;
        }
    }
    match geom {
        Geometry::Polygon(poly) => point_to_linestring_dist_m(lat, lon, poly.exterior()),
        Geometry::MultiPolygon(mp) => mp
            .0
            .iter()
            .map(|poly| point_to_linestring_dist_m(lat, lon, poly.exterior()))
            .fold(f64::INFINITY, f64::min),
        _ => f64::INFINITY,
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

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Polygon, coord};
    use texspace_index::{BuildConfig, IndexBuilder};
    use texspace_ingest::RawEntity;

    fn rect_poly(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Geometry<f64> {
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                coord! { x: min_lon, y: min_lat },
                coord! { x: max_lon, y: min_lat },
                coord! { x: max_lon, y: max_lat },
                coord! { x: min_lon, y: max_lat },
                coord! { x: min_lon, y: min_lat },
            ]),
            vec![],
        ))
    }

    fn make_admin(
        id: &str,
        name: &str,
        layer: Layer,
        lat: f64,
        lon: f64,
        popularity: f64,
        geometry: Geometry<f64>,
    ) -> RawEntity {
        RawEntity {
            source: Source::Overture,
            layer,
            source_id: id.to_string(),
            name: name.to_string(),
            attributes: vec![],
            shortcode: String::new(),
            lat,
            lon,
            popularity,
            parents: vec![],
            geometry,
            point_radius_m: 0.0,
        }
    }

    #[test]
    fn consolidated_city_county_and_polygon_exclusion_prevent_border_hijack() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_border_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("border.db");
        let _ = std::fs::remove_file(&db_path);

        // Mirrors real San Francisco vs Daly City / Broadmoor / Sausalito Overture geometry:
        // - `San Francisco` has a County polygon [37.708..37.812] and a point-only Locality at downtown (37.788, -122.408).
        // - `Daly City` has a Locality polygon [37.650..37.707] whose centroid (37.690, -122.472) is closer
        //   to southern SF (37.720, -122.438) than downtown SF is.
        // - `Broadmoor` is a point-only Locality in San Mateo County (37.692, -122.478) closer to Outer Sunset
        //   (37.748, -122.502) than downtown SF is.
        // - `Chinatown` is a Neighbourhood polygon strictly north of downtown [37.792..37.798] that must NOT
        //   hijack a point 800m away outside its polygon.
        let entities = vec![
            make_admin(
                "r:ca",
                "California",
                Layer::Region,
                36.70,
                -119.50,
                0.98,
                rect_poly(-124.5, 32.5, -114.0, 42.0),
            ),
            make_admin(
                "c:sf",
                "San Francisco",
                Layer::County,
                37.76,
                -122.45,
                0.78,
                rect_poly(-122.52, 37.708, -122.36, 37.812),
            ),
            make_admin(
                "c:sm",
                "San Mateo County",
                Layer::County,
                37.55,
                -122.40,
                0.77,
                rect_poly(-122.52, 37.400, -122.25, 37.7079),
            ),
            make_admin(
                "l:sf",
                "San Francisco",
                Layer::Locality,
                37.788,
                -122.408,
                0.87,
                Geometry::Point(Point::new(-122.408, 37.788)),
            ),
            make_admin(
                "l:dc",
                "Daly City",
                Layer::Locality,
                37.690,
                -122.472,
                0.70,
                rect_poly(-122.50, 37.650, -122.41, 37.707),
            ),
            make_admin(
                "l:bm",
                "Broadmoor",
                Layer::Locality,
                37.692,
                -122.478,
                0.48,
                Geometry::Point(Point::new(-122.478, 37.692)),
            ),
            make_admin(
                "n:ct",
                "Chinatown",
                Layer::Neighbourhood,
                37.795,
                -122.407,
                0.55,
                rect_poly(-122.410, 37.792, -122.403, 37.798),
            ),
        ];

        IndexBuilder::new(BuildConfig::default())
            .build(&db_path, entities, vec![], vec![])
            .expect("build border test db");

        let reader = IndexReader::open(&db_path).expect("open border test db");

        // 1. Southern SF (4865 Mission St) must resolve to San Francisco, NOT Daly City.
        let (h_south, _) = resolve_admin_hierarchy(&reader, 37.72047, -122.43765).unwrap();
        assert_eq!(h_south.locality.as_deref(), Some("San Francisco"));
        assert_eq!(
            resolve_enclosing_locality_name(&reader, 37.72047, -122.43765)
                .unwrap()
                .as_deref(),
            Some("San Francisco")
        );

        // 2. Outer Sunset SF must resolve to San Francisco, NOT Broadmoor or Daly City.
        let (h_sunset, _) = resolve_admin_hierarchy(&reader, 37.7485, -122.5020).unwrap();
        assert_eq!(h_sunset.locality.as_deref(), Some("San Francisco"));

        // 3. Point 900m south of Chinatown polygon (37.786, -122.407) must NOT inherit Chinatown.
        let (h_dt, _) = resolve_admin_hierarchy(&reader, 37.786, -122.407).unwrap();
        assert_eq!(h_dt.locality.as_deref(), Some("San Francisco"));
        assert_eq!(h_dt.neighbourhood.as_deref(), None);

        // 4. Real Daly City point inside Daly City polygon still resolves to Daly City.
        let (h_dc, _) = resolve_admin_hierarchy(&reader, 37.6879, -122.4702).unwrap();
        assert_eq!(h_dc.locality.as_deref(), Some("Daly City"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
