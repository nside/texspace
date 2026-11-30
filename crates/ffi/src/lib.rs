#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::PathBuf;
use std::str::FromStr;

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

/// Opaque handle returned to C / Python / Go / Node FFI callers.
pub struct TexspaceHandle {
    engine: TexspaceEngine,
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

/// Open a TEXSPACE single DB or partitioned index directory (`data/index`).
/// Returns `NULL` on error.
#[unsafe(no_mangle)]
pub extern "C" fn texspace_open(db_path: *const c_char) -> *mut TexspaceHandle {
    let Some(path_str) = cstr_to_str(db_path) else {
        return std::ptr::null_mut();
    };
    match TexspaceEngine::open(&PathBuf::from(path_str)) {
        Ok(engine) => Box::into_raw(Box::new(TexspaceHandle { engine })),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Open a TEXSPACE index with optional private overlay SQLite shards (JSON string array in `overlays_json`).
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
    match TexspaceEngine::open_with_overlays(&PathBuf::from(path_str), &overlays) {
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
        Ok(engine) => Box::into_raw(Box::new(TexspaceHandle { engine })),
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
    json_to_c(&serde_json::to_value(h.engine.metadata()).unwrap_or_else(|_| json!({})))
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
    let fmt = parsed_opts.format.as_deref().unwrap_or("compact");
    match h.engine.query(q, &opts) {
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
    match h.engine.structured(&req) {
        Ok(resp) => {
            let out = match fmt.as_str() {
                "pelias" => to_pelias_structured_geojson(&resp),
                "raw" => serde_json::to_value(&resp).unwrap_or_else(|_| json!({})),
                _ => to_compact_structured_json(&resp),
            };
            json_to_c(&out)
        }
        Err(e) => err_to_c("structured_failed", e.to_string()),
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
    let opts = ReverseOptions {
        limit: if limit == 0 { 5 } else { limit },
        max_radius_m: if radius_m <= 0.0 { 2_500.0 } else { radius_m },
    };
    let fmt = cstr_to_str(format).unwrap_or("compact");
    match h.engine.reverse(lat, lon, &opts) {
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
    let opts = QueryOptions {
        limit: if parsed_opts.limit == 0 { 5 } else { parsed_opts.limit },
        focus_point: parsed_opts.focus_lat.zip(parsed_opts.focus_lon),
        boundary_rect: parsed_opts.boundary_rect,
        ..QueryOptions::default()
    };
    let fmt = parsed_opts.format.as_deref().unwrap_or("compact");
    match h.engine.autocomplete(pref, &opts) {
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

    let mut req = if let Some(q) = val.get("query").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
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

    match h.engine.nearby(&req) {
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
    let prof = match cstr_to_str(profile) {
        Some(p) if !p.trim().is_empty() => match RankingProfile::from_str(p) {
            Ok(pr) => pr,
            Err(e) => return err_to_c("invalid_profile", e.to_string()),
        },
        _ => RankingProfile::Balanced,
    };
    let opts = QueryOptions {
        limit: if limit == 0 { 1 } else { limit },
        profile: prof,
        ..QueryOptions::default()
    };
    let results: Vec<Value> = queries
        .par_iter()
        .map(|q| match h.engine.query(q, &opts) {
            Ok(resp) => to_compact_search_json(&resp),
            Err(e) => json!({ "query": q, "error": e.to_string() }),
        })
        .collect();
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
    match h.engine.geoip(ip_str) {
        Ok(res) => json_to_c(&serde_json::to_value(&res).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("geoip_failed", e.to_string()),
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
    match h.engine.geoip_batch(&ips) {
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
    match h.engine.timezone(lat, lon, ts_opt) {
        Ok(res) => json_to_c(&serde_json::to_value(&res).unwrap_or_else(|_| json!({}))),
        Err(e) => err_to_c("timezone_failed", e.to_string()),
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
    let coords: Vec<(f64, f64, Option<i64>)> = points
        .iter()
        .map(|p| (p.lat, p.lon, p.timestamp))
        .collect();
    match h.engine.timezone_batch(&coords) {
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
}
