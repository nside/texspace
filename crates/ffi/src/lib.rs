#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, OnceLock, RwLock};

use rayon::prelude::*;
use serde::Deserialize;
use serde_json::{json, Value};
use texspace_engine::{
    parse_relational_query, to_compact_nearby_json, to_compact_reverse_json,
    to_compact_search_json, to_compact_structured_json, to_pelias_geojson,
    to_pelias_nearby_geojson, to_pelias_reverse_geojson, to_pelias_structured_geojson,
    CardinalDirection, NearbyQuery, QueryOptions, RankingProfile, ReverseOptions, StructuredQuery,
    TexspaceEngine,
};

fn is_txg_path(p: &Path) -> bool {
    p.join("router.txg").is_file()
        || p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("txg"))
}

enum FfiEngine {
    Sqlite(Box<TexspaceEngine>),
    Txg {
        engine: texspace_txg::TxgLocalEngine,
        shards: usize,
        version: u8,
    },
}

impl FfiEngine {
    fn open(path: &Path, overlays: &[PathBuf]) -> Result<Self, String> {
        if is_txg_path(path) {
            let ov_strs: Vec<String> = overlays
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            let engine = texspace_txg::TxgLocalEngine::open(path)
                .map_err(|e| e.to_string())?
                .with_overlays(ov_strs);
            let (shards, version) = engine.warm_router().map_err(|e| e.to_string())?;
            Ok(Self::Txg {
                engine,
                shards,
                version,
            })
        } else if overlays.is_empty() {
            Ok(Self::Sqlite(Box::new(
                TexspaceEngine::open(path).map_err(|e| e.to_string())?,
            )))
        } else {
            Ok(Self::Sqlite(Box::new(
                TexspaceEngine::open_with_overlays(path, overlays).map_err(|e| e.to_string())?,
            )))
        }
    }
}

fn txg_hits_to_pelias(query: &str, hits: &[texspace_txg::TxgHit]) -> Value {
    let features: Vec<Value> = hits
        .iter()
        .map(|h| {
            let mut props = json!({
                "label": h.label,
                "name": h.name,
                "layer": h.layer,
                "match_level": h.match_level,
                "confidence": h.confidence,
                "shard_id": h.shard_id,
                "housenumber": h.housenumber,
                "unit": h.unit,
                "apn": h.apn,
                "postalcode": h.postcode,
                "conflicting_tokens": h.conflicting_tokens,
            });
            if let Some(ref c) = h.components {
                if let Some(obj) = props.as_object_mut() {
                    if let Some(ref v) = c.street {
                        obj.insert("street".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.neighbourhood {
                        obj.insert("neighbourhood".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.locality {
                        obj.insert("locality".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.county {
                        obj.insert("county".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.region {
                        obj.insert("region".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.country {
                        obj.insert("country".to_string(), json!(v));
                    }
                    if let Some(ref v) = c.country_code {
                        obj.insert("country_code".to_string(), json!(v));
                    }
                }
            }
            json!({
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [h.lon, h.lat] },
                "properties": props,
            })
        })
        .collect();
    json!({
        "type": "FeatureCollection",
        "geocoding": {
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "texspace_txg",
            "query": { "text": query },
        },
        "features": features,
    })
}

fn txg_reverse_to_pelias(resp: &texspace_txg::TxgReverseResponse) -> Value {
    let features: Vec<Value> = resp
        .results
        .iter()
        .map(|h| {
            json!({
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [h.lon, h.lat] },
                "properties": {
                    "label": h.label,
                    "name": h.name,
                    "layer": h.layer,
                    "match_level": h.match_level,
                    "distance": h.distance_m / 1000.0,
                    "distance_m": h.distance_m,
                    "confidence": h.confidence,
                    "housenumber": h.housenumber,
                    "street": h.components.street,
                    "neighbourhood": h.components.neighbourhood,
                    "locality": h.components.locality,
                    "county": h.components.county,
                    "region": h.components.region,
                    "postalcode": h.components.postcode,
                    "country": h.components.country,
                    "country_code": h.components.country_code,
                    "apn": h.apn,
                }
            })
        })
        .collect();
    json!({
        "type": "FeatureCollection",
        "geocoding": {
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "texspace_txg",
            "query": { "point.lat": resp.lat, "point.lon": resp.lon },
        },
        "features": features,
    })
}

fn txg_nearby_to_pelias(resp: &texspace_txg::TxgNearbyResponse) -> Value {
    let features: Vec<Value> = resp
        .results
        .iter()
        .map(|h| {
            json!({
                "type": "Feature",
                "geometry": { "type": "Point", "coordinates": [h.lon, h.lat] },
                "properties": {
                    "label": h.label,
                    "name": h.name,
                    "layer": h.layer,
                    "category": h.category,
                    "distance": h.distance_m / 1000.0,
                    "distance_m": h.distance_m,
                    "bearing_deg": h.bearing_deg,
                    "shard_id": h.shard_id,
                    "id": h.id,
                    "properties": h.properties,
                }
            })
        })
        .collect();
    json!({
        "type": "FeatureCollection",
        "geocoding": {
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "texspace_txg",
            "anchor": {
                "label": resp.anchor_label,
                "lat": resp.anchor_lat,
                "lon": resp.anchor_lon,
            },
            "radius_m": resp.radius_m,
        },
        "features": features,
    })
}

/// Opaque handle returned to C / Python / Go / Node FFI callers (supports SQLite shards and local `mmap` `.txg` directories).
pub struct TexspaceHandle {
    engine: FfiEngine,
}

/// Opaque handle for zero-SQLite `mmap` TXG v2/v3 archives (`TxgLocalEngine`).
pub struct TexspaceTxgHandle {
    engine: texspace_txg::TxgLocalEngine,
}

/// Open a local TXG v2/v3 directory (`router.txg` + `shards/*.txg`) or standalone `.txg` file
/// using zero-copy `mmap` and a 16-shard `SharedBlockCache`. Returns `NULL` on error.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_open_txg(txg_path: *const c_char) -> *mut TexspaceTxgHandle {
    let Some(path_str) = cstr_to_str(txg_path) else {
        return std::ptr::null_mut();
    };
    match texspace_txg::TxgLocalEngine::open(path_str) {
        Ok(engine) => {
            let _ = engine.warm_router();
            Box::into_raw(Box::new(TexspaceTxgHandle { engine }))
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// Free a handle returned by `texspace_open_txg`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_close_txg(handle: *mut TexspaceTxgHandle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

/// Forward search on an `mmap` TXG v2/v3 handle (`focus_lat`/`focus_lon` = `NaN` when unfocused).
/// Caller must free the returned string with `texspace_free_string`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_txg_search_json(
    handle: *const TexspaceTxgHandle,
    query: *const c_char,
    limit: usize,
    focus_lat: f64,
    focus_lon: f64,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("NULL_HANDLE", "null TXG handle");
    }
    let Some(q) = cstr_to_str(query) else {
        return err_to_c("INVALID_QUERY", "null or invalid UTF-8 query");
    };
    let h = unsafe { &*handle };
    let opts = texspace_txg::TxgQueryOptions {
        limit: limit.clamp(1, 50),
        focus_lat: focus_lat.is_finite().then_some(focus_lat),
        focus_lon: focus_lon.is_finite().then_some(focus_lon),
    };
    match h.engine.search(q, &opts) {
        Ok(resp) => json_to_c(&serde_json::to_value(resp).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("SEARCH_ERROR", e.to_string()),
    }
}

/// Reverse geocode `(lat, lon)` on an `mmap` TXG v2/v3 handle (uses TXS3 1-RTT `RGEO` tiles!).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_txg_reverse_json(
    handle: *const TexspaceTxgHandle,
    lat: f64,
    lon: f64,
    limit: usize,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("NULL_HANDLE", "null TXG handle");
    }
    let h = unsafe { &*handle };
    match h.engine.reverse(lat, lon, limit.clamp(1, 25)) {
        Ok(resp) => json_to_c(&serde_json::to_value(resp).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("REVERSE_ERROR", e.to_string()),
    }
}

/// Address verification on an `mmap` TXG v2/v3 handle.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_txg_verify_json(
    handle: *const TexspaceTxgHandle,
    query: *const c_char,
    focus_lat: f64,
    focus_lon: f64,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("NULL_HANDLE", "null TXG handle");
    }
    let Some(q) = cstr_to_str(query) else {
        return err_to_c("INVALID_QUERY", "null or invalid UTF-8 query");
    };
    let h = unsafe { &*handle };
    let opts = texspace_txg::TxgQueryOptions {
        limit: 5,
        focus_lat: focus_lat.is_finite().then_some(focus_lat),
        focus_lon: focus_lon.is_finite().then_some(focus_lon),
    };
    match h.engine.verify(q, &opts) {
        Ok(resp) => json_to_c(&serde_json::to_value(resp).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("VERIFY_ERROR", e.to_string()),
    }
}

/// Typeahead autocomplete on an `mmap` TXG v2/v3 handle.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_txg_autocomplete_json(
    handle: *const TexspaceTxgHandle,
    prefix: *const c_char,
    limit: usize,
    focus_lat: f64,
    focus_lon: f64,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("NULL_HANDLE", "null TXG handle");
    }
    let Some(q) = cstr_to_str(prefix) else {
        return err_to_c("INVALID_QUERY", "null or invalid UTF-8 prefix");
    };
    let h = unsafe { &*handle };
    let opts = texspace_txg::TxgQueryOptions {
        limit: limit.clamp(1, 25),
        focus_lat: focus_lat.is_finite().then_some(focus_lat),
        focus_lon: focus_lon.is_finite().then_some(focus_lon),
    };
    match h.engine.autocomplete(q, &opts) {
        Ok(resp) => json_to_c(&serde_json::to_value(resp).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("AUTOCOMPLETE_ERROR", e.to_string()),
    }
}

fn cstr_to_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

fn to_c_string(s: String) -> *mut c_char {
    // Strip any embedded NUL bytes defensively so CString::new cannot fail.
    let clean = s.replace('\0', "");
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{}").unwrap())
        .into_raw()
}

fn json_to_c(val: &Value) -> *mut c_char {
    to_c_string(serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string()))
}

fn err_to_c(code: &str, msg: impl Into<String>) -> *mut c_char {
    json_to_c(&json!({
        "error": {
            "code": code,
            "message": msg.into(),
        }
    }))
}

/// Open a TEXSPACE SQLite shard DB, partitioned SQLite directory (`router.db`),
/// or local `mmap` TXG v2/v3 archive (`router.txg` / `*.txg`).
/// Returns `NULL` on error.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_open(db_path: *const c_char) -> *mut TexspaceHandle {
    let Some(path_str) = cstr_to_str(db_path) else {
        return std::ptr::null_mut();
    };
    match FfiEngine::open(&PathBuf::from(path_str), &[]) {
        Ok(engine) => Box::into_raw(Box::new(TexspaceHandle { engine })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Open a TEXSPACE index (SQLite or `.txg`) with optional private overlay shards/files (JSON string array in `overlays_json`).
/// Pass `NULL` or `""` for `overlays_json` if no overlays are mounted.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_open_with_overlays(
    db_path: *const c_char,
    overlays_json: *const c_char,
) -> *mut TexspaceHandle {
    let Some(path_str) = cstr_to_str(db_path) else {
        return std::ptr::null_mut();
    };
    let overlays: Vec<PathBuf> = match cstr_to_str(overlays_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str::<Vec<String>>(s) {
            Ok(list) => list.into_iter().map(PathBuf::from).collect(),
            Err(_) => return std::ptr::null_mut(),
        },
        _ => Vec::new(),
    };
    match FfiEngine::open(&PathBuf::from(path_str), &overlays) {
        Ok(engine) => Box::into_raw(Box::new(TexspaceHandle { engine })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Open 1..N standalone mobile SQLite packs (`packs_json`: JSON string array of `.db` paths,
/// e.g. `["/docs/world_base.db", "/docs/sf_bay.db"]`) with optional private overlay paths.
/// Returns `NULL` on error.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_open_packs(
    packs_json: *const c_char,
    overlays_json: *const c_char,
) -> *mut TexspaceHandle {
    let Some(packs_str) = cstr_to_str(packs_json) else {
        return std::ptr::null_mut();
    };
    let packs: Vec<PathBuf> = match serde_json::from_str::<Vec<String>>(packs_str) {
        Ok(list) if !list.is_empty() => list.into_iter().map(PathBuf::from).collect(),
        _ => return std::ptr::null_mut(),
    };
    let overlays: Vec<PathBuf> = match cstr_to_str(overlays_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str::<Vec<String>>(s) {
            Ok(list) => list.into_iter().map(PathBuf::from).collect(),
            Err(_) => return std::ptr::null_mut(),
        },
        _ => Vec::new(),
    };
    match TexspaceEngine::open_packs_with_overlays(&packs, &overlays) {
        Ok(engine) => Box::into_raw(Box::new(TexspaceHandle {
            engine: FfiEngine::Sqlite(Box::new(engine)),
        })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Return static NUL-terminated crate version string (do NOT free).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_version() -> *const c_char {
    static VERSION: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
    VERSION.as_ptr() as *const c_char
}

/// Stream-decompress a `.zst` mobile pack file (`src_zst_path`) to `dst_path` using pure-Rust
/// `ruzstd` (zero external zstd dependency on iOS / Android).
/// Returns `0` on success, or a negative error code on failure.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_decompress_zstd(
    src_zst_path: *const c_char,
    dst_path: *const c_char,
) -> i32 {
    let (Some(src_str), Some(dst_str)) = (cstr_to_str(src_zst_path), cstr_to_str(dst_path)) else {
        return -1;
    };
    let src_file = match std::fs::File::open(src_str) {
        Ok(f) => f,
        Err(_) => return -2,
    };
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, src_file);
    let mut decoder = match ruzstd::decoding::StreamingDecoder::new(&mut reader) {
        Ok(d) => d,
        Err(_) => return -3,
    };
    let dst_file = match std::fs::File::create(dst_str) {
        Ok(f) => f,
        Err(_) => return -4,
    };
    let mut writer = std::io::BufWriter::with_capacity(64 * 1024, dst_file);
    if std::io::copy(&mut decoder, &mut writer).is_err() {
        let _ = std::fs::remove_file(dst_str);
        return -5;
    }
    if std::io::Write::flush(&mut writer).is_err() {
        let _ = std::fs::remove_file(dst_str);
        return -6;
    }
    0
}

/// Free a handle opened via `texspace_open`, `texspace_open_with_overlays`, or `texspace_open_packs`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_close(handle: *mut TexspaceHandle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

/// Free a JSON string returned by any `texspace_*_json` function.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

/// Return engine & shard metadata as a UTF-8 JSON string (caller must free with `texspace_free_string`).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_meta_json(handle: *const TexspaceHandle) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let h = unsafe { &*handle };
    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            json_to_c(&serde_json::to_value(eng.metadata()).unwrap_or_else(|_| json!({})))
        }
        FfiEngine::Txg {
            engine,
            shards,
            version,
        } => json_to_c(&json!({
            "engine": "texspace",
            "version": env!("CARGO_PKG_VERSION"),
            "mode": "txg_mmap",
            "txg_version": version,
            "shards_count": shards,
            "timezone_loaded": engine.has_timezone(),
            "cached_blocks": engine.shared_cache().cached_blocks(),
        })),
    }
}

#[derive(Deserialize, Default)]
struct FfiSearchOpts {
    #[serde(default)]
    limit: usize,
    focus_lat: Option<f64>,
    focus_lon: Option<f64>,
    boundary_rect: Option<(f64, f64, f64, f64)>,
    profile: Option<String>,
    format: Option<String>,
    #[serde(default)]
    explain: bool,
}

/// Freeform forward geocoding. `opts_json` may be `NULL` or a JSON object `{limit, focus_lat, focus_lon, boundary_rect, profile, format, explain}`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_search_json(
    handle: *const TexspaceHandle,
    query: *const c_char,
    opts_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(q) = cstr_to_str(query) else {
        return err_to_c("invalid_utf8", "query is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    let parsed_opts: FfiSearchOpts = match cstr_to_str(opts_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(o) => o,
            Err(e) => return err_to_c("invalid_options", e.to_string()),
        },
        _ => FfiSearchOpts::default(),
    };
    let fmt = parsed_opts.format.as_deref().unwrap_or("compact");
    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let profile = match parsed_opts.profile.as_deref() {
                Some(p) => match RankingProfile::from_str(p) {
                    Ok(pr) => pr,
                    Err(e) => return err_to_c("invalid_profile", e.to_string()),
                },
                None => RankingProfile::Balanced,
            };
            let opts = QueryOptions {
                limit: if parsed_opts.limit == 0 { 5 } else { parsed_opts.limit },
                focus_point: parsed_opts.focus_lat.zip(parsed_opts.focus_lon),
                boundary_rect: parsed_opts.boundary_rect,
                explain: parsed_opts.explain,
                profile,
                ..QueryOptions::default()
            };
            match eng.query(q, &opts) {
                Ok(resp) => {
                    let val = match fmt {
                        "pelias" => to_pelias_geojson(&resp),
                        "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                        _ => to_compact_search_json(&resp),
                    };
                    json_to_c(&val)
                }
                Err(e) => err_to_c("query_failed", e.to_string()),
            }
        }
        FfiEngine::Txg { engine, .. } => {
            let opts = texspace_txg::TxgQueryOptions {
                limit: if parsed_opts.limit == 0 { 5 } else { parsed_opts.limit },
                focus_lat: parsed_opts.focus_lat,
                focus_lon: parsed_opts.focus_lon,
            };
            match engine.search(q, &opts) {
                Ok(resp) => {
                    let val = match fmt {
                        "pelias" => txg_hits_to_pelias(&resp.query, &resp.results),
                        _ => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    };
                    json_to_c(&val)
                }
                Err(e) => err_to_c("query_failed", e.to_string()),
            }
        }
    }
}

/// Structured field-level geocoding from a JSON request (`{address, housenumber, street, unit, locality, region, postalcode, apn, profile, limit, format}`).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_structured_json(
    handle: *const TexspaceHandle,
    req_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(raw) = cstr_to_str(req_json) else {
        return err_to_c("invalid_utf8", "req_json is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    let val: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_to_c("invalid_json", e.to_string()),
    };
    let fmt = val
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("compact")
        .to_string();
    let req: StructuredQuery = match serde_json::from_value(val) {
        Ok(r) => r,
        Err(e) => return err_to_c("invalid_structured_query", e.to_string()),
    };
    match &h.engine {
        FfiEngine::Sqlite(eng) => match eng.structured(&req) {
            Ok(resp) => {
                let out = match fmt.as_str() {
                    "pelias" => to_pelias_structured_geojson(&resp),
                    "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    _ => to_compact_structured_json(&resp),
                };
                json_to_c(&out)
            }
            Err(e) => err_to_c("structured_failed", e.to_string()),
        },
        FfiEngine::Txg { engine, .. } => {
            let sq = texspace_txg::TxgStructuredQuery {
                housenumber: req.housenumber.clone(),
                street: req.street.clone().or_else(|| req.address.clone()),
                unit: req.unit.clone(),
                neighbourhood: req.neighbourhood.clone(),
                locality: req.locality.clone(),
                county: req.county.clone(),
                region: req.region.clone(),
                postcode: req.postalcode.clone(),
                country: req.country.clone(),
            };
            let opts = texspace_txg::TxgQueryOptions {
                limit: if req.limit == 0 { 5 } else { req.limit.clamp(1, 50) },
                focus_lat: req.focus_point.map(|p| p.0),
                focus_lon: req.focus_point.map(|p| p.1),
            };
            match engine.structured(&sq, &opts) {
                Ok(resp) => {
                    let out = match fmt.as_str() {
                        "pelias" => {
                            let hits: Vec<texspace_txg::TxgHit> =
                                resp.results.iter().map(|s| s.hit.clone()).collect();
                            txg_hits_to_pelias(&resp.composed_query, &hits)
                        }
                        _ => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("structured_failed", e.to_string()),
            }
        }
    }
}

/// 4-tier reverse geocoding at `(lat, lon)`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_reverse_json(
    handle: *const TexspaceHandle,
    lat: f64,
    lon: f64,
    radius_m: f64,
    limit: usize,
    format: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let h = unsafe { &*handle };
    let eff_limit = if limit == 0 { 5 } else { limit };
    let fmt = cstr_to_str(format).unwrap_or("compact");
    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let opts = ReverseOptions {
                limit: eff_limit,
                max_radius_m: if radius_m <= 0.0 { 2_500.0 } else { radius_m },
            };
            match eng.reverse(lat, lon, &opts) {
                Ok(resp) => {
                    let out = match fmt {
                        "pelias" => to_pelias_reverse_geojson(&resp),
                        "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                        _ => to_compact_reverse_json(&resp),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("reverse_failed", e.to_string()),
            }
        }
        FfiEngine::Txg { engine, .. } => match engine.reverse(lat, lon, eff_limit) {
            Ok(resp) => {
                let out = match fmt {
                    "pelias" => txg_reverse_to_pelias(&resp),
                    _ => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                };
                json_to_c(&out)
            }
            Err(e) => err_to_c("reverse_failed", e.to_string()),
        },
    }
}

/// Sub-2ms prefix autocomplete.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_autocomplete_json(
    handle: *const TexspaceHandle,
    prefix: *const c_char,
    opts_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(pref) = cstr_to_str(prefix) else {
        return err_to_c("invalid_utf8", "prefix is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    let parsed_opts: FfiSearchOpts = match cstr_to_str(opts_json) {
        Some(s) if !s.trim().is_empty() => match serde_json::from_str(s) {
            Ok(o) => o,
            Err(e) => return err_to_c("invalid_options", e.to_string()),
        },
        _ => FfiSearchOpts::default(),
    };
    let fmt = parsed_opts.format.as_deref().unwrap_or("compact");
    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let opts = QueryOptions {
                limit: if parsed_opts.limit == 0 { 5 } else { parsed_opts.limit },
                focus_point: parsed_opts.focus_lat.zip(parsed_opts.focus_lon),
                boundary_rect: parsed_opts.boundary_rect,
                ..QueryOptions::default()
            };
            match eng.autocomplete(pref, &opts) {
                Ok(resp) => {
                    let out = match fmt {
                        "pelias" => to_pelias_geojson(&resp),
                        "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                        _ => to_compact_search_json(&resp),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("autocomplete_failed", e.to_string()),
            }
        }
        FfiEngine::Txg { engine, .. } => {
            let opts = texspace_txg::TxgQueryOptions {
                limit: if parsed_opts.limit == 0 { 5 } else { parsed_opts.limit },
                focus_lat: parsed_opts.focus_lat,
                focus_lon: parsed_opts.focus_lon,
            };
            match engine.autocomplete(pref, &opts) {
                Ok(resp) => {
                    let out = match fmt {
                        "pelias" => txg_hits_to_pelias(&resp.query, &resp.results),
                        _ => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("autocomplete_failed", e.to_string()),
            }
        }
    }
}

/// Relational spatial proximity & directional search from JSON (`{query, what, anchor, lat, lon, radius_m, direction, limit, format}`).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_nearby_json(
    handle: *const TexspaceHandle,
    req_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(raw) = cstr_to_str(req_json) else {
        return err_to_c("invalid_utf8", "req_json is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    let val: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_to_c("invalid_json", e.to_string()),
    };
    let fmt = val
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("compact");

    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let mut req = if let Some(q) = val
                .get("query")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                match parse_relational_query(q) {
                    Some(parsed) => parsed,
                    None => return err_to_c("unparseable_relational_query", format!("cannot parse '{q}'")),
                }
            } else {
                NearbyQuery::default()
            };
            if let Some(w) = val.get("what").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                req.what = Some(w.to_string());
            }
            if let Some(a) = val.get("anchor").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                req.anchor_query = Some(a.to_string());
            }
            if let Some(pt) = val
                .get("lat")
                .and_then(Value::as_f64)
                .zip(val.get("lon").and_then(Value::as_f64))
            {
                req.anchor_point = Some(pt);
            }
            if let Some(r) = val.get("radius_m").and_then(Value::as_f64) {
                req.radius_m = r;
            }
            if let Some(d) = val.get("direction").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                match CardinalDirection::from_str(d) {
                    Ok(dir) => req.direction = Some(dir),
                    Err(e) => return err_to_c("invalid_direction", e.to_string()),
                }
            }
            if let Some(lim) = val.get("limit").and_then(Value::as_u64) {
                req.limit = lim as usize;
            }
            match eng.nearby(&req) {
                Ok(resp) => {
                    let out = match fmt {
                        "pelias" => to_pelias_nearby_geojson(&resp),
                        "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                        _ => to_compact_nearby_json(&resp),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("nearby_failed", e.to_string()),
            }
        }
        FfiEngine::Txg { engine, .. } => {
            let req = texspace_txg::TxgNearbyRequest {
                query: val
                    .get("query")
                    .or_else(|| val.get("anchor"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from),
                category: val
                    .get("what")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from),
                lat: val.get("lat").and_then(Value::as_f64),
                lon: val.get("lon").and_then(Value::as_f64),
                radius_m: val.get("radius_m").and_then(Value::as_f64).unwrap_or(2_000.0),
                limit: val.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize,
                include_planet: true,
                include_overlays: true,
                focus_lat: None,
                focus_lon: None,
                direction: val
                    .get("direction")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from),
            };
            match engine.nearby(&req) {
                Ok(resp) => {
                    let out = match fmt {
                        "pelias" => txg_nearby_to_pelias(&resp),
                        _ => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    };
                    json_to_c(&out)
                }
                Err(e) => err_to_c("nearby_failed", e.to_string()),
            }
        }
    }
}

/// Parallel multi-threaded batch geocoding from a JSON string array `["query 1", "query 2", ...]`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_batch_json(
    handle: *const TexspaceHandle,
    queries_json: *const c_char,
    limit: usize,
    profile: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(raw) = cstr_to_str(queries_json) else {
        return err_to_c("invalid_utf8", "queries_json is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    let queries: Vec<String> = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_to_c("invalid_json", e.to_string()),
    };
    let eff_limit = if limit == 0 { 1 } else { limit };
    let results: Vec<Value> = match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let prof = match cstr_to_str(profile) {
                Some(p) if !p.trim().is_empty() => match RankingProfile::from_str(p) {
                    Ok(pr) => pr,
                    Err(e) => return err_to_c("invalid_profile", e.to_string()),
                },
                _ => RankingProfile::Balanced,
            };
            let opts = QueryOptions {
                limit: eff_limit,
                profile: prof,
                ..QueryOptions::default()
            };
            queries
                .par_iter()
                .map(|q| match eng.query(q, &opts) {
                    Ok(resp) => to_compact_search_json(&resp),
                    Err(e) => json!({ "query": q, "error": e.to_string() }),
                })
                .collect()
        }
        FfiEngine::Txg { engine, .. } => {
            let opts = texspace_txg::TxgQueryOptions {
                limit: eff_limit,
                ..Default::default()
            };
            queries
                .par_iter()
                .map_init(
                    || engine.make_cache(),
                    |cache, q| match engine.search_with_cache(cache, q, &opts) {
                        Ok(resp) => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                        Err(e) => json!({ "query": q, "error": e.to_string() }),
                    },
                )
                .collect()
        }
    };
    json_to_c(&json!({ "count": results.len(), "results": results }))
}

/// Offline GeoIP lookup (IPv4/IPv6 + ASN/org + RFC private/bogon classification).
/// Automatically uses any `geoip.db` sibling attached to the engine.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_geoip_json(
    handle: *const TexspaceHandle,
    ip: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(ip_str) = cstr_to_str(ip) else {
        return err_to_c("invalid_utf8", "ip is null or invalid UTF-8");
    };
    let h = unsafe { &*handle };
    match &h.engine {
        FfiEngine::Sqlite(eng) => match eng.geoip(ip_str) {
            Ok(res) => json_to_c(&serde_json::to_value(&res).unwrap_or_else(|_| json!({}))),
            Err(e) => err_to_c("geoip_failed", e.to_string()),
        },
        FfiEngine::Txg { .. } => err_to_c("geoip_unavailable", "geoip requires a SQLite directory with geoip.db"),
    }
}

/// Batch offline GeoIP lookup from a JSON string array `["8.8.8.8", "2606:4700:4700::1111", ...]`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_geoip_batch_json(
    handle: *const TexspaceHandle,
    ips_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(raw) = cstr_to_str(ips_json) else {
        return err_to_c("invalid_utf8", "ips_json is null or invalid UTF-8");
    };
    let ips: Vec<String> = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_to_c("invalid_json", e.to_string()),
    };
    let h = unsafe { &*handle };
    match &h.engine {
        FfiEngine::Sqlite(eng) => match eng.geoip_batch(&ips) {
            Ok(items) => {
                let results: Vec<Value> = items
                    .into_iter()
                    .zip(ips.iter())
                    .map(|(r, ip)| match r {
                        Ok(g) => serde_json::to_value(&g).unwrap_or_else(|_| json!({})),
                        Err(msg) => json!({ "ip": ip, "found": false, "error": msg }),
                    })
                    .collect();
                json_to_c(&json!({ "count": results.len(), "results": results }))
            }
            Err(e) => err_to_c("geoip_failed", e.to_string()),
        },
        FfiEngine::Txg { .. } => err_to_c("geoip_unavailable", "geoip requires a SQLite directory with geoip.db"),
    }
}

/// Offline sub-millisecond IANA Timezone lookup at `(lat, lon)`.
/// Pass `timestamp == i64::MIN` (`INT64_MIN`) to evaluate at the current wall-clock UTC time;
/// otherwise `timestamp` is Unix epoch seconds (past, present, or future).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_timezone_json(
    handle: *const TexspaceHandle,
    lat: f64,
    lon: f64,
    timestamp: i64,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let h = unsafe { &*handle };
    let ts_opt = if timestamp == i64::MIN {
        None
    } else {
        Some(timestamp)
    };
    match &h.engine {
        FfiEngine::Sqlite(eng) => match eng.timezone(lat, lon, ts_opt) {
            Ok(res) => json_to_c(&serde_json::to_value(&res).unwrap_or_else(|_| json!({}))),
            Err(e) => err_to_c("timezone_failed", e.to_string()),
        },
        FfiEngine::Txg { engine, .. } => match engine.timezone(lat, lon, ts_opt) {
            Ok(res) => json_to_c(&serde_json::to_value(&res).unwrap_or_else(|_| json!({}))),
            Err(e) => err_to_c("timezone_failed", e.to_string()),
        },
    }
}

#[derive(Deserialize)]
struct FfiTzPoint {
    #[serde(default)]
    id: Option<String>,
    lat: f64,
    lon: f64,
    #[serde(default)]
    timestamp: Option<i64>,
}

/// Batch offline IANA Timezone lookup from a JSON array of `{lat, lon, timestamp?, id?}` objects.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_timezone_batch_json(
    handle: *const TexspaceHandle,
    points_json: *const c_char,
) -> *mut c_char {
    if handle.is_null() {
        return err_to_c("null_handle", "TexspaceHandle is null");
    }
    let Some(raw) = cstr_to_str(points_json) else {
        return err_to_c("invalid_utf8", "points_json is null or invalid UTF-8");
    };
    let points: Vec<FfiTzPoint> = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => return err_to_c("invalid_json", e.to_string()),
    };
    let h = unsafe { &*handle };
    match &h.engine {
        FfiEngine::Sqlite(eng) => {
            let coords: Vec<(f64, f64, Option<i64>)> = points
                .iter()
                .map(|p| (p.lat, p.lon, p.timestamp))
                .collect();
            match eng.timezone_batch(&coords) {
                Ok(items) => {
                    let results: Vec<Value> = items
                        .into_iter()
                        .zip(points.iter())
                        .map(|(r, p)| match r {
                            Ok(tz) => {
                                let mut v = serde_json::to_value(&tz).unwrap_or_else(|_| json!({}));
                                if let Some(ref id_str) = p.id {
                                    if let Some(obj) = v.as_object_mut() {
                                        obj.insert("id".to_string(), json!(id_str));
                                    }
                                }
                                v
                            }
                            Err(msg) => json!({ "id": p.id, "lat": p.lat, "lon": p.lon, "error": msg }),
                        })
                        .collect();
                    json_to_c(&json!({ "count": results.len(), "results": results }))
                }
                Err(e) => err_to_c("timezone_failed", e.to_string()),
            }
        }
        FfiEngine::Txg { engine, .. } => {
            let results: Vec<Value> = points
                .par_iter()
                .map(|p| match engine.timezone(p.lat, p.lon, p.timestamp) {
                    Ok(tz) => {
                        let mut v = serde_json::to_value(&tz).unwrap_or_else(|_| json!({}));
                        if let Some(ref id_str) = p.id {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("id".to_string(), json!(id_str));
                            }
                        }
                        v
                    }
                    Err(e) => json!({ "id": p.id, "lat": p.lat, "lon": p.lon, "error": e.to_string() }),
                })
                .collect();
            json_to_c(&json!({ "count": results.len(), "results": results }))
        }
    }
}

// ---------------------------------------------------------------------------
// Thread-safe cached engine pool + vectorized Rayon batch FFI (DuckDB / SQL)
// ---------------------------------------------------------------------------

static ENGINE_CACHE: OnceLock<RwLock<HashMap<String, Arc<FfiEngine>>>> = OnceLock::new();

fn cached_engine(db_path: &str) -> Result<Arc<FfiEngine>, String> {
    let cache = ENGINE_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Ok(guard) = cache.read() {
        if let Some(eng) = guard.get(db_path) {
            return Ok(Arc::clone(eng));
        }
    }
    let opened = Arc::new(
        FfiEngine::open(&PathBuf::from(db_path), &[])
            .map_err(|e| format!("failed to open texspace index `{db_path}`: {e}"))?,
    );
    if let Ok(mut guard) = cache.write() {
        let entry = guard
            .entry(db_path.to_string())
            .or_insert_with(|| Arc::clone(&opened));
        return Ok(Arc::clone(entry));
    }
    Ok(opened)
}

/// Flat C struct representing one top-1 geocoding result for vectorized DuckDB STRUCT output.
#[repr(C)]
pub struct TexspaceGeocodeRow {
    pub found: u8,
    pub lat: f64,
    pub lon: f64,
    pub confidence: f64,
    pub label: *mut c_char,
    pub match_level: *mut c_char,
    pub housenumber: *mut c_char,
    pub unit: *mut c_char,
    pub apn: *mut c_char,
}

fn opt_str_to_c(opt: Option<String>) -> *mut c_char {
    match opt {
        Some(s) if !s.is_empty() => to_c_string(s),
        _ => std::ptr::null_mut(),
    }
}

fn read_str_slice(ptrs: *const *const c_char, lens: *const usize, count: usize) -> Vec<Option<String>> {
    if ptrs.is_null() || lens.is_null() || count == 0 {
        return Vec::new();
    }
    let p_slice = unsafe { std::slice::from_raw_parts(ptrs, count) };
    let l_slice = unsafe { std::slice::from_raw_parts(lens, count) };
    (0..count)
        .map(|i| {
            let p = p_slice[i];
            if p.is_null() {
                return None;
            }
            let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, l_slice[i]) };
            std::str::from_utf8(bytes).ok().map(str::to_string)
        })
        .collect()
}

/// Vectorized Rayon batch top-1 geocoding backed by the global cached engine pool.
/// Returns `0` on success and writes `count` rows into `out_rows`; returns non-zero and writes an
/// owned error string into `*out_err` if an engine cannot be opened.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_cached_geocode_batch(
    db_ptrs: *const *const c_char,
    db_lens: *const usize,
    q_ptrs: *const *const c_char,
    q_lens: *const usize,
    count: usize,
    out_rows: *mut TexspaceGeocodeRow,
    out_err: *mut *mut c_char,
) -> i32 {
    if count == 0 || out_rows.is_null() {
        return 0;
    }
    let dbs = read_str_slice(db_ptrs, db_lens, count);
    let queries = read_str_slice(q_ptrs, q_lens, count);

    // Pre-open all distinct non-null db paths up front so any open error fails fast.
    let mut engines: HashMap<String, Arc<FfiEngine>> = HashMap::new();
    for p in dbs.iter().flatten() {
        if !engines.contains_key(p) {
            match cached_engine(p) {
                Ok(eng) => {
                    engines.insert(p.clone(), eng);
                }
                Err(msg) => {
                    if !out_err.is_null() {
                        unsafe { *out_err = to_c_string(msg) };
                    }
                    return 1;
                }
            }
        }
    }

    struct OwnedGeoRow {
        found: u8,
        lat: f64,
        lon: f64,
        confidence: f64,
        label: Option<String>,
        match_level: Option<String>,
        housenumber: Option<String>,
        unit: Option<String>,
        apn: Option<String>,
    }
    let empty_row = || OwnedGeoRow {
        found: 0,
        lat: 0.0,
        lon: 0.0,
        confidence: 0.0,
        label: None,
        match_level: None,
        housenumber: None,
        unit: None,
        apn: None,
    };
    let opts = QueryOptions {
        limit: 1,
        ..QueryOptions::default()
    };
    let txg_opts = texspace_txg::TxgQueryOptions {
        limit: 1,
        ..Default::default()
    };
    let rows: Vec<OwnedGeoRow> = (0..count)
        .into_par_iter()
        .map(|i| {
            let (Some(db), Some(q)) = (&dbs[i], &queries[i]) else {
                return empty_row();
            };
            let trimmed = q.trim();
            if trimmed.is_empty() {
                return empty_row();
            }
            match engines[db].as_ref() {
                FfiEngine::Sqlite(eng) => match eng.query(trimmed, &opts) {
                    Ok(resp) => match resp.results.into_iter().next() {
                        Some(top) => OwnedGeoRow {
                            found: 1,
                            lat: top.lat,
                            lon: top.lon,
                            confidence: top.confidence,
                            label: Some(top.label),
                            match_level: Some(top.match_level),
                            housenumber: top.housenumber,
                            unit: top.unit,
                            apn: top.apn,
                        },
                        None => empty_row(),
                    },
                    Err(_) => empty_row(),
                },
                FfiEngine::Txg { engine, .. } => match engine.search(trimmed, &txg_opts) {
                    Ok(resp) => match resp.results.into_iter().next() {
                        Some(top) => OwnedGeoRow {
                            found: 1,
                            lat: top.lat,
                            lon: top.lon,
                            confidence: top.confidence,
                            label: Some(top.label),
                            match_level: Some(top.match_level),
                            housenumber: top.housenumber,
                            unit: top.unit,
                            apn: top.apn,
                        },
                        None => empty_row(),
                    },
                    Err(_) => empty_row(),
                },
            }
        })
        .collect();

    let out_slice = unsafe { std::slice::from_raw_parts_mut(out_rows, count) };
    for (dst, src) in out_slice.iter_mut().zip(rows) {
        *dst = TexspaceGeocodeRow {
            found: src.found,
            lat: src.lat,
            lon: src.lon,
            confidence: src.confidence,
            label: opt_str_to_c(src.label),
            match_level: opt_str_to_c(src.match_level),
            housenumber: opt_str_to_c(src.housenumber),
            unit: opt_str_to_c(src.unit),
            apn: opt_str_to_c(src.apn),
        };
    }
    0
}

/// Free all heap-allocated strings inside an array of `TexspaceGeocodeRow`.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_free_geocode_rows(rows: *mut TexspaceGeocodeRow, count: usize) {
    if rows.is_null() || count == 0 {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(rows, count) };
    for r in slice {
        texspace_free_string(r.label);
        texspace_free_string(r.match_level);
        texspace_free_string(r.housenumber);
        texspace_free_string(r.unit);
        texspace_free_string(r.apn);
        r.label = std::ptr::null_mut();
        r.match_level = std::ptr::null_mut();
        r.housenumber = std::ptr::null_mut();
        r.unit = std::ptr::null_mut();
        r.apn = std::ptr::null_mut();
    }
}

/// Vectorized Rayon batch compact-JSON geocoding (`out_jsons[i]` is NULL on NULL input).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_cached_geocode_json_batch(
    db_ptrs: *const *const c_char,
    db_lens: *const usize,
    q_ptrs: *const *const c_char,
    q_lens: *const usize,
    count: usize,
    out_jsons: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if count == 0 || out_jsons.is_null() {
        return 0;
    }
    let dbs = read_str_slice(db_ptrs, db_lens, count);
    let queries = read_str_slice(q_ptrs, q_lens, count);
    let mut engines: HashMap<String, Arc<FfiEngine>> = HashMap::new();
    for p in dbs.iter().flatten() {
        if !engines.contains_key(p) {
            match cached_engine(p) {
                Ok(eng) => {
                    engines.insert(p.clone(), eng);
                }
                Err(msg) => {
                    if !out_err.is_null() {
                        unsafe { *out_err = to_c_string(msg) };
                    }
                    return 1;
                }
            }
        }
    }
    let opts = QueryOptions {
        limit: 3,
        ..QueryOptions::default()
    };
    let txg_opts = texspace_txg::TxgQueryOptions {
        limit: 3,
        ..Default::default()
    };
    let outs: Vec<Option<String>> = (0..count)
        .into_par_iter()
        .map(|i| {
            let (Some(db), Some(q)) = (&dbs[i], &queries[i]) else {
                return None;
            };
            let v = match engines[db].as_ref() {
                FfiEngine::Sqlite(eng) => match eng.query(q.trim(), &opts) {
                    Ok(resp) => to_compact_search_json(&resp),
                    Err(e) => json!({ "error": { "code": "query_failed", "message": e.to_string() } }),
                },
                FfiEngine::Txg { engine, .. } => match engine.search(q.trim(), &txg_opts) {
                    Ok(resp) => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    Err(e) => json!({ "error": { "code": "query_failed", "message": e.to_string() } }),
                },
            };
            Some(serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string()))
        })
        .collect();
    let dst = unsafe { std::slice::from_raw_parts_mut(out_jsons, count) };
    for (slot, s) in dst.iter_mut().zip(outs) {
        *slot = opt_str_to_c(s);
    }
    0
}

/// Vectorized Rayon batch reverse geocoding (`out_jsons[i]` is NULL if `valid[i] == 0`).
#[unsafe(no_mangle)]
pub extern "C" fn texspace_cached_reverse_batch(
    db_ptrs: *const *const c_char,
    db_lens: *const usize,
    lats: *const f64,
    lons: *const f64,
    valid: *const u8,
    count: usize,
    out_jsons: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if count == 0 || out_jsons.is_null() || lats.is_null() || lons.is_null() || valid.is_null() {
        return 0;
    }
    let dbs = read_str_slice(db_ptrs, db_lens, count);
    let lat_s = unsafe { std::slice::from_raw_parts(lats, count) };
    let lon_s = unsafe { std::slice::from_raw_parts(lons, count) };
    let val_s = unsafe { std::slice::from_raw_parts(valid, count) };
    let mut engines: HashMap<String, Arc<FfiEngine>> = HashMap::new();
    for p in dbs.iter().flatten() {
        if !engines.contains_key(p) {
            match cached_engine(p) {
                Ok(eng) => {
                    engines.insert(p.clone(), eng);
                }
                Err(msg) => {
                    if !out_err.is_null() {
                        unsafe { *out_err = to_c_string(msg) };
                    }
                    return 1;
                }
            }
        }
    }
    let opts = ReverseOptions {
        max_radius_m: 250.0,
        limit: 1,
    };
    let outs: Vec<Option<String>> = (0..count)
        .into_par_iter()
        .map(|i| {
            if val_s[i] == 0 {
                return None;
            }
            let db = dbs[i].as_deref()?;
            let v = match engines[db].as_ref() {
                FfiEngine::Sqlite(eng) => match eng.reverse(lat_s[i], lon_s[i], &opts) {
                    Ok(resp) => to_compact_reverse_json(&resp),
                    Err(e) => json!({ "error": { "code": "reverse_failed", "message": e.to_string() } }),
                },
                FfiEngine::Txg { engine, .. } => match engine.reverse(lat_s[i], lon_s[i], 1) {
                    Ok(resp) => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                    Err(e) => json!({ "error": { "code": "reverse_failed", "message": e.to_string() } }),
                },
            };
            Some(serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string()))
        })
        .collect();
    let dst = unsafe { std::slice::from_raw_parts_mut(out_jsons, count) };
    for (slot, s) in dst.iter_mut().zip(outs) {
        *slot = opt_str_to_c(s);
    }
    0
}

/// Vectorized Rayon batch offline GeoIP lookup.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_cached_geoip_batch(
    db_ptrs: *const *const c_char,
    db_lens: *const usize,
    ip_ptrs: *const *const c_char,
    ip_lens: *const usize,
    count: usize,
    out_jsons: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if count == 0 || out_jsons.is_null() {
        return 0;
    }
    let dbs = read_str_slice(db_ptrs, db_lens, count);
    let ips = read_str_slice(ip_ptrs, ip_lens, count);
    let mut engines: HashMap<String, Arc<FfiEngine>> = HashMap::new();
    for p in dbs.iter().flatten() {
        if !engines.contains_key(p) {
            match cached_engine(p) {
                Ok(eng) => {
                    engines.insert(p.clone(), eng);
                }
                Err(msg) => {
                    if !out_err.is_null() {
                        unsafe { *out_err = to_c_string(msg) };
                    }
                    return 1;
                }
            }
        }
    }
    let outs: Vec<Option<String>> = (0..count)
        .into_par_iter()
        .map(|i| {
            let (Some(db), Some(ip)) = (&dbs[i], &ips[i]) else {
                return None;
            };
            let v = match engines[db].as_ref() {
                FfiEngine::Sqlite(eng) => match eng.geoip(ip.trim()) {
                    Ok(res) => serde_json::to_value(&res).unwrap_or_else(|_| json!({})),
                    Err(e) => json!({ "error": { "code": "geoip_failed", "message": e.to_string() } }),
                },
                FfiEngine::Txg { .. } => json!({ "error": { "code": "geoip_unavailable", "message": "geoip requires a SQLite directory with geoip.db" } }),
            };
            Some(serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string()))
        })
        .collect();
    let dst = unsafe { std::slice::from_raw_parts_mut(out_jsons, count) };
    for (slot, s) in dst.iter_mut().zip(outs) {
        *slot = opt_str_to_c(s);
    }
    0
}

/// Vectorized Rayon batch offline IANA timezone lookup.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_cached_timezone_batch(
    db_ptrs: *const *const c_char,
    db_lens: *const usize,
    lats: *const f64,
    lons: *const f64,
    valid: *const u8,
    count: usize,
    out_jsons: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> i32 {
    if count == 0 || out_jsons.is_null() || lats.is_null() || lons.is_null() || valid.is_null() {
        return 0;
    }
    let dbs = read_str_slice(db_ptrs, db_lens, count);
    let lat_s = unsafe { std::slice::from_raw_parts(lats, count) };
    let lon_s = unsafe { std::slice::from_raw_parts(lons, count) };
    let val_s = unsafe { std::slice::from_raw_parts(valid, count) };
    let mut engines: HashMap<String, Arc<FfiEngine>> = HashMap::new();
    for p in dbs.iter().flatten() {
        if !engines.contains_key(p) {
            match cached_engine(p) {
                Ok(eng) => {
                    engines.insert(p.clone(), eng);
                }
                Err(msg) => {
                    if !out_err.is_null() {
                        unsafe { *out_err = to_c_string(msg) };
                    }
                    return 1;
                }
            }
        }
    }
    let outs: Vec<Option<String>> = (0..count)
        .into_par_iter()
        .map(|i| {
            if val_s[i] == 0 {
                return None;
            }
            let db = dbs[i].as_deref()?;
            let v = match engines[db].as_ref() {
                FfiEngine::Sqlite(eng) => match eng.timezone(lat_s[i], lon_s[i], None) {
                    Ok(res) => serde_json::to_value(&res).unwrap_or_else(|_| json!({})),
                    Err(e) => json!({ "error": { "code": "timezone_failed", "message": e.to_string() } }),
                },
                FfiEngine::Txg { engine, .. } => match engine.timezone(lat_s[i], lon_s[i], None) {
                    Ok(res) => serde_json::to_value(&res).unwrap_or_else(|_| json!({})),
                    Err(e) => json!({ "error": { "code": "timezone_failed", "message": e.to_string() } }),
                },
            };
            Some(serde_json::to_string(&v).unwrap_or_else(|_| "{}".to_string()))
        })
        .collect();
    let dst = unsafe { std::slice::from_raw_parts_mut(out_jsons, count) };
    for (slot, s) in dst.iter_mut().zip(outs) {
        *slot = opt_str_to_c(s);
    }
    0
}

/// Free an array of `*mut c_char` strings returned by the cached batch helpers.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_free_string_array(arr: *mut *mut c_char, count: usize) {
    if arr.is_null() || count == 0 {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(arr, count) };
    for p in slice {
        texspace_free_string(*p);
        *p = std::ptr::null_mut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Geometry, Point};
    use texspace_index::{BuildConfig, IndexBuilder};
    use texspace_ingest::{Layer, RawEntity, Source};
    use texspace_text::normalize_attribute;

    #[test]
    fn ffi_version_and_open_packs_roundtrip() {
        let ver = unsafe { CStr::from_ptr(texspace_version()) }
            .to_str()
            .unwrap();
        assert!(!ver.is_empty());

        // Null / invalid safety
        assert!(texspace_open_packs(std::ptr::null(), std::ptr::null()).is_null());
        let empty = CString::new("[]").unwrap();
        assert!(texspace_open_packs(empty.as_ptr(), std::ptr::null()).is_null());

        // Build two tiny standalone packs and open them together through the C ABI
        let uniq = format!(
            "texspace_ffi_packs_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let tmp = std::env::temp_dir().join(uniq);
        std::fs::create_dir_all(&tmp).unwrap();
        let p1 = tmp.join("world_base.db");
        let p2 = tmp.join("sf.db");

        {
            let entities = vec![RawEntity {
                source: Source::Wof,
                layer: Layer::Locality,
                source_id: "wof:tokyo".into(),
                name: "Tokyo".into(),
                shortcode: String::new(),
                lat: 35.6762,
                lon: 139.6503,
                popularity: 0.96,
                attributes: vec![normalize_attribute("Tokyo")],
                parents: vec![],
                geometry: Geometry::Point(Point::new(139.6503, 35.6762)),
                point_radius_m: 8000.0,
            }];
            IndexBuilder::new(BuildConfig::default())
                .build(&p1, entities, Vec::new(), Vec::new())
                .unwrap();
        }
        {
            let entities = vec![RawEntity {
                source: Source::Geonames,
                layer: Layer::Landmark,
                source_id: "gn:5352844".into(),
                name: "Golden Gate Bridge".into(),
                shortcode: String::new(),
                lat: 37.8199,
                lon: -122.4783,
                popularity: 0.96,
                attributes: vec![normalize_attribute("Golden Gate Bridge")],
                parents: vec![],
                geometry: Geometry::Point(Point::new(-122.4783, 37.8199)),
                point_radius_m: 500.0,
            }];
            IndexBuilder::new(BuildConfig::default())
                .build(&p2, entities, Vec::new(), Vec::new())
                .unwrap();
        }

        let packs_json = serde_json::to_string(&vec![
            p1.to_string_lossy().into_owned(),
            p2.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let c_packs = CString::new(packs_json).unwrap();
        let handle = texspace_open_packs(c_packs.as_ptr(), std::ptr::null());
        assert!(!handle.is_null(), "texspace_open_packs should open 2 packs");

        let q = CString::new("Golden Gate Bridge").unwrap();
        let opts = CString::new(r#"{"limit":3,"profile":"balanced"}"#).unwrap();
        let raw_ptr = texspace_search_json(handle, q.as_ptr(), opts.as_ptr());
        assert!(!raw_ptr.is_null());
        let resp_str = unsafe { CStr::from_ptr(raw_ptr) }.to_str().unwrap().to_owned();
        texspace_free_string(raw_ptr);
        let v: Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(v["results"][0]["label"], "Golden Gate Bridge");

        let q2 = CString::new("Tokyo").unwrap();
        let raw_ptr2 = texspace_search_json(handle, q2.as_ptr(), opts.as_ptr());
        let resp_str2 = unsafe { CStr::from_ptr(raw_ptr2) }.to_str().unwrap().to_owned();
        texspace_free_string(raw_ptr2);
        let v2: Value = serde_json::from_str(&resp_str2).unwrap();
        assert_eq!(v2["results"][0]["label"], "Tokyo");

        let rev_fmt = CString::new("compact").unwrap();
        let rev_ptr = texspace_reverse_json(handle, 37.8199, -122.4783, 500.0, 3, rev_fmt.as_ptr());
        assert!(!rev_ptr.is_null());
        let rev_str = unsafe { CStr::from_ptr(rev_ptr) }.to_str().unwrap().to_owned();
        texspace_free_string(rev_ptr);
        let vr: Value = serde_json::from_str(&rev_str).unwrap();
        assert_eq!(vr["results"][0]["label"], "Golden Gate Bridge");

        texspace_close(handle);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ffi_decompress_zstd_roundtrip() {
        assert_ne!(texspace_decompress_zstd(std::ptr::null(), std::ptr::null()), 0);
        let uniq = format!(
            "texspace_ffi_zstd_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let tmp = std::env::temp_dir().join(uniq);
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("sample.zst");
        let dst = tmp.join("sample.out");
        let zst_bytes: &[u8] = &[
            40, 181, 47, 253, 4, 88, 121, 0, 0, 104, 101, 108, 108, 111, 32, 116, 101, 120, 115,
            112, 97, 99, 101, 33, 148, 178, 225, 79,
        ];
        std::fs::write(&src, zst_bytes).unwrap();
        let c_src = CString::new(src.to_string_lossy().as_ref()).unwrap();
        let c_dst = CString::new(dst.to_string_lossy().as_ref()).unwrap();
        assert_eq!(texspace_decompress_zstd(c_src.as_ptr(), c_dst.as_ptr()), 0);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "hello texspace!");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ffi_open_and_cached_batch_support_local_txg_v3() {
        let uniq = format!(
            "texspace_ffi_txg_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let tmp = std::env::temp_dir().join(uniq);
        std::fs::create_dir_all(&tmp).unwrap();
        let db = tmp.join("sf.db");
        let shard = tmp.join("sf.txg");
        IndexBuilder::new(BuildConfig::default())
            .build(
                &db,
                vec![RawEntity {
                    source: Source::Geonames,
                    layer: Layer::Landmark,
                    source_id: "gn:5352844".into(),
                    name: "Golden Gate Bridge".into(),
                    shortcode: String::new(),
                    lat: 37.8199,
                    lon: -122.4783,
                    popularity: 0.96,
                    attributes: vec![normalize_attribute("Golden Gate Bridge")],
                    parents: vec![],
                    geometry: Geometry::Point(Point::new(-122.4783, 37.8199)),
                    point_radius_m: 500.0,
                }],
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
        texspace_index::export_sqlite_shard_to_txg_with_opts(
            "us_ca",
            &db,
            None,
            &shard,
            "sf.txg",
            0,
            texspace_index::TxgPackOptions {
                format_version: 4,
                compression: texspace_txg::Compression::Lz4,
            },
        )
        .unwrap();

        let c_path = CString::new(shard.to_string_lossy().as_ref()).unwrap();
        let handle = texspace_open(c_path.as_ptr());
        assert!(!handle.is_null(), "texspace_open must open .txg files/dirs");

        let q = CString::new("Golden Gate Bridge").unwrap();
        let opts_pelias = CString::new(r#"{"limit":3,"format":"pelias"}"#).unwrap();
        let raw_ptr = texspace_search_json(handle, q.as_ptr(), opts_pelias.as_ptr());
        let resp_str = unsafe { CStr::from_ptr(raw_ptr) }.to_str().unwrap().to_owned();
        texspace_free_string(raw_ptr);
        let v: Value = serde_json::from_str(&resp_str).unwrap();
        assert_eq!(v["type"], "FeatureCollection");
        assert_eq!(v["features"][0]["properties"]["label"], "Golden Gate Bridge");

        // DuckDB vectorized cached batch must also auto-open `.txg`
        let db_bytes = shard.to_string_lossy().into_owned();
        let q_str = "Golden Gate Bridge";
        let db_ptrs = [db_bytes.as_ptr() as *const c_char];
        let db_lens = [db_bytes.len()];
        let q_ptrs = [q_str.as_ptr() as *const c_char];
        let q_lens = [q_str.len()];
        let mut out_rows = [TexspaceGeocodeRow {
            found: 0,
            lat: 0.0,
            lon: 0.0,
            confidence: 0.0,
            label: std::ptr::null_mut(),
            match_level: std::ptr::null_mut(),
            housenumber: std::ptr::null_mut(),
            unit: std::ptr::null_mut(),
            apn: std::ptr::null_mut(),
        }];
        let mut out_err: *mut c_char = std::ptr::null_mut();
        let rc = texspace_cached_geocode_batch(
            db_ptrs.as_ptr(),
            db_lens.as_ptr(),
            q_ptrs.as_ptr(),
            q_lens.as_ptr(),
            1,
            out_rows.as_mut_ptr(),
            &mut out_err,
        );
        assert_eq!(rc, 0);
        assert_eq!(out_rows[0].found, 1);
        let lbl = unsafe { CStr::from_ptr(out_rows[0].label) }.to_str().unwrap();
        assert_eq!(lbl, "Golden Gate Bridge");
        texspace_free_geocode_rows(out_rows.as_mut_ptr(), 1);

        texspace_close(handle);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
