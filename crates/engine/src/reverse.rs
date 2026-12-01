use std::collections::HashMap;
use std::time::Instant;

use anyhow::Result;
use geo::{Contains, Coord, Geometry, LineString, Point};
use serde::{Deserialize, Serialize};
use texspace_index::{EntityRecord, IndexReader};
use texspace_ingest::{Layer, Source};
use texspace_spatial::cover::is_valid_lat_lon;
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
            let mut h = hierarchy.clone();
            if !p.postcode.is_empty() {
                h.postalcode = Some(p.postcode.clone());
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
            let label = format_reverse_label(&name, &h);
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
    let layer_specs: &[(Layer, &[(f64, usize)], f64, f64)] = &[
        // (layer, &[(dlat, limit)], early_stop_point_dist_m, max_centroid_fallback_m)
        (Layer::Neighbourhood, &[(0.015, 250), (0.06, 500), (0.20, 1000)], 0.0, 1_200.0),
        (Layer::Macrohood, &[(0.02, 250), (0.08, 500), (0.25, 1000)], 0.0, 2_000.0),
        (Layer::PostalCode, &[(0.015, 300), (0.06, 600), (0.25, 1000)], 800.0, 5_000.0),
        (Layer::Locality, &[(0.02, 300), (0.10, 600), (0.45, 1200)], 0.0, 15_000.0),
    ];

    // Best match per layer: (exact_pip, geom_bbox_area_deg2, centroid_dist_m, EntityRecord)
    let mut best_by_layer: HashMap<Layer, (bool, f64, f64, EntityRecord)> = HashMap::new();

    for &(layer, rings, early_stop_pt_m, max_fallback_dist) in layer_specs {
        let mut best: Option<(bool, f64, f64, EntityRecord)> = None;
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
                let contains = geom_contains_point(ent.geometry.as_ref(), lat, lon);
                let dist = haversine_meters(lat, lon, ent.lat, ent.lon);
                if !contains && dist > max_fallback_dist {
                    continue;
                }
                let area = if contains {
                    geom_bbox_area_deg2(ent.geometry.as_ref())
                } else {
                    f64::INFINITY
                };
                let replace = match &best {
                    None => true,
                    Some((prev_c, prev_area, prev_d, _)) => {
                        if contains != *prev_c {
                            contains
                        } else if contains {
                            // Prefer the most specific (smallest) containing polygon, then closest centroid.
                            (area < *prev_area * 0.999)
                                || ((area - *prev_area).abs() <= *prev_area * 0.001 && dist < *prev_d)
                        } else {
                            dist < *prev_d
                        }
                    }
                };
                if replace {
                    best = Some((contains, area, dist, ent));
                }
            }
            // Stop widening as soon as an exact polygon PIP match is found, or a very close
            // point-only postal code matched in the tight ring.
            if let Some((is_pip, _, dist_m, _)) = &best {
                if *is_pip || (early_stop_pt_m > 0.0 && *dist_m <= early_stop_pt_m) {
                    break;
                }
            }
        }
        if let Some(found) = best {
            best_by_layer.insert(layer, found);
        }
    }

    let mut parent_ids: Vec<i64> = Vec::new();
    let mut fallback_ent: Option<EntityRecord> = None;

    let macrohood_is_pip = best_by_layer
        .get(&Layer::Macrohood)
        .map(|b| b.0)
        .unwrap_or(false);
    let locality_is_pip = best_by_layer
        .get(&Layer::Locality)
        .map(|b| b.0)
        .unwrap_or(false);

    // Only attach a point-only Neighbourhood or Macrohood when it is very close (<= 400m) or
    // no exact enclosing Locality polygon matched (prevents nearby enclaves/points like Vatican
    // City 1.9km away from hijacking an address inside Roma + Trastevere).
    if let Some((is_pip, _, dist_m, e)) = best_by_layer.get(&Layer::Neighbourhood) {
        if *is_pip || !locality_is_pip || *dist_m <= 400.0 {
            h.neighbourhood = Some(e.name.clone());
            parent_ids.extend_from_slice(&e.parents);
        }
    }
    if let Some((is_pip, _, dist_m, e)) = best_by_layer.get(&Layer::Macrohood) {
        if *is_pip || !locality_is_pip || *dist_m <= 400.0 {
            h.macrohood = Some(e.name.clone());
            parent_ids.extend_from_slice(&e.parents);
            if *is_pip {
                fallback_ent = Some(e.clone());
            }
        }
    }
    if let Some((_, _, _, e)) = best_by_layer.get(&Layer::PostalCode) {
        h.postalcode = Some(e.name.clone());
        parent_ids.extend_from_slice(&e.parents);
        if fallback_ent.is_none() {
            fallback_ent = Some(e.clone());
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
            .is_some_and(|(_, _, dist_m, loc)| loc.popularity >= 0.80 && *dist_m <= 15_000.0);
        if keep_major_city {
            if let Some((_, _, _, e)) = best_by_layer.get(&Layer::Locality) {
                h.locality = Some(e.name.clone());
                parent_ids.extend_from_slice(&e.parents);
            }
        } else if let Some((_, _, _, m)) = best_by_layer.get(&Layer::Macrohood) {
            h.locality = Some(m.name.clone());
            fallback_ent = Some(m.clone());
        }
    } else if let Some((_, _, _, e)) = best_by_layer.get(&Layer::Locality) {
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

    // Separate, dedicated PIP lookups for County, Region, and Country so large county counts
    // never starve Region rows, huge states (Queensland, New York, Texas, WA) whose centroids sit
    // >8° away always match PIP, and Overture shards without `wof_labels` still populate `country`.
    let mut county_pip: Option<EntityRecord> = None;
    if h.county.is_none() || (!locality_is_pip && !macrohood_is_pip) {
        let dlat_c = 1.5;
        let dlon_c = dlat_c / cos_lat;
        let counties = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::County],
            lat - dlat_c,
            lon - dlon_c,
            lat + dlat_c,
            lon + dlon_c,
            250,
        )?;
        let mut best_area = f64::INFINITY;
        for ent in counties {
            if geom_contains_point(ent.geometry.as_ref(), lat, lon) {
                let area = geom_bbox_area_deg2(ent.geometry.as_ref());
                if area < best_area {
                    best_area = area;
                    county_pip = Some(ent);
                }
            }
        }
        if let Some(ref c) = county_pip {
            if h.county.is_none() {
                h.county = Some(c.name.clone());
            }
            if fallback_ent.is_none() {
                fallback_ent = Some(c.clone());
            }
        }
    }

    if h.region.is_none() || fallback_ent.is_none() {
        let regions = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::Region],
            -90.0,
            -180.0,
            90.0,
            180.0,
            200,
        )?;
        let mut best_region: Option<(f64, EntityRecord)> = None;
        for ent in regions {
            if geom_contains_point(ent.geometry.as_ref(), lat, lon) {
                let area = geom_bbox_area_deg2(ent.geometry.as_ref());
                if best_region.as_ref().is_none_or(|(pa, _)| area < *pa) {
                    best_region = Some((area, ent));
                }
            }
        }
        if let Some((_, reg)) = best_region {
            if h.region.is_none() {
                h.region = Some(reg.name.clone());
            }
            if fallback_ent.is_none() {
                fallback_ent = Some(reg);
            }
        }
    }

    let mut country_area_deg2 = f64::INFINITY;
    if h.country.is_none() {
        let countries = reader.fetch_entities_by_layers_in_bbox(
            &[Layer::Country],
            -90.0,
            -180.0,
            90.0,
            180.0,
            60,
        )?;
        let mut best_country: Option<(f64, EntityRecord)> = None;
        for ent in countries {
            if geom_contains_point(ent.geometry.as_ref(), lat, lon) {
                let area = geom_bbox_area_deg2(ent.geometry.as_ref());
                if best_country.as_ref().is_none_or(|(pa, _)| area < *pa) {
                    best_country = Some((area, ent));
                }
            }
        }
        if let Some((area, ctry)) = best_country {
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
            .is_some_and(|(_, _, d, _)| *d > 1_500.0);
        if loc_too_far {
            if let Some(c) = county_pip {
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
