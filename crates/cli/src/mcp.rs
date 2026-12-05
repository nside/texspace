use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::Result;
use rayon::prelude::*;
use serde_json::{json, Value};
use texspace_engine::{
    parse_relational_query, to_compact_nearby_json, to_compact_reverse_json,
    to_compact_search_json, to_compact_structured_json, CardinalDirection, NearbyQuery,
    QueryOptions, RankingProfile, ReverseOptions, StructuredQuery, TexspaceEngine,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Run a pure-Rust Model Context Protocol (MCP) JSON-RPC 2.0 server over stdin/stdout.
/// Exposes 9 self-describing, read-only spatial tools returning compact agent-friendly JSON.
pub fn run_mcp_server(
    db_path: PathBuf,
    overlays: Vec<PathBuf>,
    geoip_path: Option<PathBuf>,
    tz_path: Option<PathBuf>,
) -> Result<()> {
    if crate::eval::is_txg_path(&db_path) {
        return run_mcp_server_txg(db_path, overlays, tz_path);
    }
    let mut engine = TexspaceEngine::open_with_overlays(&db_path, &overlays)?;
    if let Some(gp) = geoip_path {
        engine.attach_geoip(&gp)?;
    }
    if let Some(tp) = tz_path {
        engine.attach_timezone(&tp)?;
    }
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": {
                        "code": -32700,
                        "message": format!("Parse error: {e}")
                    }
                });
                serde_json::to_writer(&mut stdout, &err_resp)?;
                writeln!(stdout)?;
                stdout.flush()?;
                continue;
            }
        };

        if let Some(resp) = handle_mcp_request(&engine, &req) {
            serde_json::to_writer(&mut stdout, &resp)?;
            writeln!(stdout)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Zero-SQLite `mmap` TXG v2/v3 MCP JSON-RPC 2.0 server (`texspace mcp --db <txg_dir>`).
fn run_mcp_server_txg(
    txg_path: PathBuf,
    overlays: Vec<PathBuf>,
    tz_path: Option<PathBuf>,
) -> Result<()> {
    let ov_strs: Vec<String> = overlays
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let tz_str = tz_path.map(|p| p.to_string_lossy().into_owned());
    let engine = texspace_txg::TxgLocalEngine::open(&txg_path)?
        .with_overlays(ov_strs)
        .with_tz_path(tz_str);
    let (shards, version) = engine.warm_router()?;
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                serde_json::to_writer(&mut stdout, &err_resp)?;
                writeln!(stdout)?;
                stdout.flush()?;
                continue;
            }
        };
        if let Some(resp) = handle_mcp_request_txg(&engine, shards, version, &req) {
            serde_json::to_writer(&mut stdout, &resp)?;
            writeln!(stdout)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn handle_mcp_request_txg(
    engine: &texspace_txg::TxgLocalEngine,
    shards: usize,
    version: u8,
    req: &Value,
) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "texspace", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "texspace zero-SQLite mmap TXG geocoding server."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_catalog() })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let outcome: Result<Value, String> = match tool_name {
                "geocode_search" => {
                    let q = args.get("query").and_then(Value::as_str).unwrap_or("");
                    let opts = texspace_txg::TxgQueryOptions {
                        limit: args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize,
                        focus_lat: args.get("focus_lat").and_then(Value::as_f64),
                        focus_lon: args.get("focus_lon").and_then(Value::as_f64),
                    };
                    engine
                        .search(q, &opts)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "geocode_structured" => {
                    let sq = texspace_txg::TxgStructuredQuery {
                        housenumber: args.get("housenumber").and_then(Value::as_str).map(String::from),
                        street: args
                            .get("street")
                            .or_else(|| args.get("address"))
                            .and_then(Value::as_str)
                            .map(String::from),
                        unit: args.get("unit").and_then(Value::as_str).map(String::from),
                        neighbourhood: args.get("neighbourhood").and_then(Value::as_str).map(String::from),
                        locality: args.get("locality").and_then(Value::as_str).map(String::from),
                        county: args.get("county").and_then(Value::as_str).map(String::from),
                        region: args.get("region").and_then(Value::as_str).map(String::from),
                        postcode: args
                            .get("postalcode")
                            .or_else(|| args.get("postcode"))
                            .and_then(Value::as_str)
                            .map(String::from),
                        country: args.get("country").and_then(Value::as_str).map(String::from),
                    };
                    let opts = texspace_txg::TxgQueryOptions {
                        limit: args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize,
                        ..Default::default()
                    };
                    engine
                        .structured(&sq, &opts)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "geocode_reverse" => {
                    let lat = args.get("lat").and_then(Value::as_f64).unwrap_or(0.0);
                    let lon = args.get("lon").and_then(Value::as_f64).unwrap_or(0.0);
                    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize;
                    engine
                        .reverse(lat, lon, limit)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "geocode_autocomplete" => {
                    let q = args
                        .get("text")
                        .or_else(|| args.get("query"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let opts = texspace_txg::TxgQueryOptions {
                        limit: args.get("limit").and_then(Value::as_u64).unwrap_or(5) as usize,
                        focus_lat: args.get("focus_lat").and_then(Value::as_f64),
                        focus_lon: args.get("focus_lon").and_then(Value::as_f64),
                    };
                    engine
                        .autocomplete(q, &opts)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "geocode_nearby" => {
                    let req = texspace_txg::TxgNearbyRequest {
                        query: args.get("query").and_then(Value::as_str).map(String::from),
                        category: args.get("what").and_then(Value::as_str).map(String::from),
                        lat: args.get("lat").and_then(Value::as_f64),
                        lon: args.get("lon").and_then(Value::as_f64),
                        radius_m: args.get("radius_m").and_then(Value::as_f64).unwrap_or(2_000.0),
                        limit: args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize,
                        include_planet: true,
                        include_overlays: true,
                        focus_lat: None,
                        focus_lon: None,
                        direction: args.get("direction").and_then(Value::as_str).map(String::from),
                    };
                    engine
                        .nearby(&req)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "geocode_batch" => {
                    let list: Vec<String> = args
                        .get("queries")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect()
                        })
                        .unwrap_or_default();
                    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(1) as usize;
                    let opts = texspace_txg::TxgQueryOptions {
                        limit,
                        ..Default::default()
                    };
                    let results: Vec<Value> = list
                        .par_iter()
                        .map_init(
                            || engine.make_cache(),
                            |cache, q| {
                                let r = engine.search_with_cache(cache, q, &opts).ok();
                                json!({ "query": q, "results": r.map(|x| x.results).unwrap_or_default() })
                            },
                        )
                        .collect();
                    Ok(json!({ "count": results.len(), "results": results }))
                }
                "geocode_timezone" => {
                    let lat = args.get("lat").and_then(Value::as_f64).unwrap_or(f64::NAN);
                    let lon = args.get("lon").and_then(Value::as_f64).unwrap_or(f64::NAN);
                    let ts = args.get("timestamp").and_then(Value::as_i64);
                    engine
                        .timezone(lat, lon, ts)
                        .map(|r| serde_json::to_value(r).unwrap_or_else(|_| json!({})))
                        .map_err(|e| e.to_string())
                }
                "index_info" => Ok(json!({
                    "backend": "txg_mmap",
                    "txg_version": version,
                    "shards": shards,
                    "timezone_loaded": engine.has_timezone(),
                    "cached_blocks": engine.shared_cache().cached_blocks(),
                })),
                other => Err(format!("Unsupported tool '{other}' in TXG mode")),
            };
            Ok(match outcome {
                Ok(payload) => {
                    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": payload,
                        "isError": false
                    })
                }
                Err(msg) => json!({
                    "content": [{ "type": "text", "text": msg }],
                    "isError": true
                }),
            })
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };
    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }),
    })
}

/// Pure, hermetic MCP JSON-RPC 2.0 request dispatcher (returns `None` for notifications).
pub fn handle_mcp_request(engine: &TexspaceEngine, req: &Value) -> Option<Value> {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned();

    // JSON-RPC notifications have no `id` and expect no reply.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "texspace",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "texspace is a local sub-2ms spatial geocoding and location search engine. Use geocode_search for freeform addresses/APNs/intersections/POIs, geocode_structured for fielded forms, geocode_reverse for lat/lon lookup, geocode_autocomplete for partial prefixes, geocode_nearby for relational queries ('hospitals within 2km of SFO', '200m north of Market and Castro'), geocode_batch for multi-address lists, geocode_geoip for offline IPv4/IPv6 geolocation, geocode_timezone for offline IANA timezone + DST + local time lookup, and index_info to inspect coverage. Always check `match_level`, `confidence`, `unmatched_tokens`, and `conflicting_tokens`."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": mcp_tool_catalog() })),
        "tools/call" => {
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            Ok(dispatch_tool_call(engine, tool_name, &args))
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": res
        }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

fn dispatch_tool_call(engine: &TexspaceEngine, name: &str, args: &Value) -> Value {
    let outcome: Result<Value, String> = match name {
        "geocode_search" => tool_geocode_search(engine, args),
        "geocode_structured" => tool_geocode_structured(engine, args),
        "geocode_reverse" => tool_geocode_reverse(engine, args),
        "geocode_autocomplete" => tool_geocode_autocomplete(engine, args),
        "geocode_nearby" => tool_geocode_nearby(engine, args),
        "geocode_batch" => tool_geocode_batch(engine, args),
        "geocode_geoip" => tool_geocode_geoip(engine, args),
        "geocode_timezone" => tool_geocode_timezone(engine, args),
        "index_info" => Ok(serde_json::to_value(engine.metadata()).unwrap_or_else(|_| json!({}))),
        other => Err(format!(
            "Unknown tool '{other}'. Available tools: geocode_search, geocode_structured, geocode_reverse, geocode_autocomplete, geocode_nearby, geocode_batch, geocode_geoip, geocode_timezone, index_info"
        )),
    };

    match outcome {
        Ok(payload) => {
            let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
            json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": payload,
                "isError": false
            })
        }
        Err(msg) => json!({
            "content": [{ "type": "text", "text": msg }],
            "isError": true
        }),
    }
}

fn tool_geocode_search(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required string argument 'query'".to_string())?;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 25) as usize;
    let profile = match args.get("profile").and_then(Value::as_str) {
        Some(p) => RankingProfile::from_str(p).map_err(|e| e.to_string())?,
        None => RankingProfile::Balanced,
    };
    let focus_point = args
        .get("focus_lat")
        .and_then(Value::as_f64)
        .zip(args.get("focus_lon").and_then(Value::as_f64));
    let explain = args.get("explain").and_then(Value::as_bool).unwrap_or(false);

    let opts = QueryOptions {
        limit,
        focus_point,
        profile,
        explain,
        ..QueryOptions::default()
    };
    let resp = engine.query(query, &opts).map_err(|e| e.to_string())?;
    Ok(to_compact_search_json(&resp))
}

fn tool_geocode_structured(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let opt_str = |k: &str| args.get(k).and_then(Value::as_str).map(String::from);
    let profile = match args.get("profile").and_then(Value::as_str) {
        Some(p) => RankingProfile::from_str(p).map_err(|e| e.to_string())?,
        None => RankingProfile::Balanced,
    };
    let req = StructuredQuery {
        address: opt_str("address"),
        housenumber: opt_str("housenumber"),
        street: opt_str("street"),
        unit: opt_str("unit"),
        neighbourhood: opt_str("neighbourhood"),
        locality: opt_str("locality"),
        county: opt_str("county"),
        region: opt_str("region"),
        postalcode: opt_str("postalcode"),
        country: opt_str("country"),
        apn: opt_str("apn"),
        profile,
        limit: args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 25) as usize,
        focus_point: args
            .get("focus_lat")
            .and_then(Value::as_f64)
            .zip(args.get("focus_lon").and_then(Value::as_f64)),
        ..StructuredQuery::default()
    };
    let resp = engine.structured(&req).map_err(|e| e.to_string())?;
    Ok(to_compact_structured_json(&resp))
}

fn tool_geocode_reverse(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let lat = args
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing required number argument 'lat'".to_string())?;
    let lon = args
        .get("lon")
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing required number argument 'lon'".to_string())?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(format!("coordinates ({lat}, {lon}) out of WGS84 range"));
    }
    let opts = ReverseOptions {
        limit: args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 25) as usize,
        max_radius_m: args
            .get("radius_m")
            .and_then(Value::as_f64)
            .unwrap_or(2_500.0)
            .clamp(25.0, 50_000.0),
    };
    let resp = engine.reverse(lat, lon, &opts).map_err(|e| e.to_string())?;
    Ok(to_compact_reverse_json(&resp))
}

fn tool_geocode_autocomplete(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let text = args
        .get("prefix")
        .or_else(|| args.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required string argument 'prefix'".to_string())?;
    let opts = QueryOptions {
        limit: args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 25) as usize,
        focus_point: args
            .get("focus_lat")
            .and_then(Value::as_f64)
            .zip(args.get("focus_lon").and_then(Value::as_f64)),
        ..QueryOptions::default()
    };
    let resp = engine.autocomplete(text, &opts).map_err(|e| e.to_string())?;
    Ok(to_compact_search_json(&resp))
}

fn tool_geocode_nearby(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let mut req = if let Some(q) = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parse_relational_query(q).ok_or_else(|| {
            format!("could not parse relational query '{q}'; try 'hospitals within 2km of SFO' or pass explicit 'what', 'anchor', and 'radius_m'")
        })?
    } else {
        NearbyQuery::default()
    };

    if let Some(w) = args.get("what").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        req.what = Some(w.to_string());
    }
    if let Some(a) = args
        .get("anchor")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        req.anchor_query = Some(a.to_string());
    }
    if let Some(pt) = args
        .get("lat")
        .and_then(Value::as_f64)
        .zip(args.get("lon").and_then(Value::as_f64))
    {
        req.anchor_point = Some(pt);
    }
    if let Some(r) = args.get("radius_m").and_then(Value::as_f64) {
        req.radius_m = r;
    }
    if let Some(d) = args.get("direction").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        req.direction = Some(CardinalDirection::from_str(d).map_err(|e| e.to_string())?);
    }
    req.limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(10)
        .clamp(1, 50) as usize;

    if req.anchor_query.is_none() && req.anchor_point.is_none() {
        return Err("nearby requires 'query', 'anchor', or 'lat'+'lon'".to_string());
    }
    let resp = engine.nearby(&req).map_err(|e| e.to_string())?;
    Ok(to_compact_nearby_json(&resp))
}

fn tool_geocode_batch(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    let queries = args
        .get("queries")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing required array argument 'queries'".to_string())?;
    if queries.len() > 1_000 {
        return Err(format!(
            "geocode_batch accepts at most 1,000 queries per MCP call (got {})",
            queries.len()
        ));
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .clamp(1, 10) as usize;
    let profile = match args.get("profile").and_then(Value::as_str) {
        Some(p) => RankingProfile::from_str(p).map_err(|e| e.to_string())?,
        None => RankingProfile::Balanced,
    };
    let q_strs: Vec<String> = queries
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    let opts = QueryOptions {
        limit,
        profile,
        ..QueryOptions::default()
    };
    let out: Vec<Value> = q_strs
        .par_iter()
        .map(|q| match engine.query(q, &opts) {
            Ok(resp) => to_compact_search_json(&resp),
            Err(e) => json!({ "query": q, "error": e.to_string() }),
        })
        .collect();
    Ok(json!({ "count": out.len(), "results": out }))
}

fn tool_geocode_geoip(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    if let Some(ip) = args
        .get("ip")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let res = engine.geoip(ip).map_err(|e| e.to_string())?;
        return serde_json::to_value(res).map_err(|e| e.to_string());
    }
    if let Some(arr) = args.get("ips").and_then(Value::as_array) {
        let ips: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if ips.is_empty() {
            return Err("'ips' array must contain at least one IP string".to_string());
        }
        if ips.len() > 1_000 {
            return Err("geocode_geoip accepts at most 1,000 IPs per tool call".to_string());
        }
        let outcomes = engine.geoip_batch(&ips).map_err(|e| e.to_string())?;
        let results: Vec<Value> = ips
            .iter()
            .zip(outcomes)
            .map(|(ip, out)| match out {
                Ok(r) => serde_json::to_value(r).unwrap_or_else(|_| json!({})),
                Err(e) => json!({ "ip": ip, "error": e }),
            })
            .collect();
        return Ok(json!({ "count": results.len(), "results": results }));
    }
    Err("missing required argument 'ip' (string) or 'ips' (array of IP strings)".to_string())
}

fn tool_geocode_timezone(engine: &TexspaceEngine, args: &Value) -> Result<Value, String> {
    if let Some(arr) = args.get("points").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err("'points' array must contain at least one {lat, lon} object".to_string());
        }
        if arr.len() > 1_000 {
            return Err("geocode_timezone accepts at most 1,000 points per tool call".to_string());
        }
        let default_ts = args.get("timestamp").and_then(Value::as_i64);
        let mut coords: Vec<(f64, f64, Option<i64>)> = Vec::with_capacity(arr.len());
        for p in arr {
            let lat = p
                .get("lat")
                .and_then(Value::as_f64)
                .ok_or_else(|| "each point must include numeric 'lat'".to_string())?;
            let lon = p
                .get("lon")
                .and_then(Value::as_f64)
                .ok_or_else(|| "each point must include numeric 'lon'".to_string())?;
            let ts = p.get("timestamp").and_then(Value::as_i64).or(default_ts);
            coords.push((lat, lon, ts));
        }
        let outcomes = engine.timezone_batch(&coords).map_err(|e| e.to_string())?;
        let results: Vec<Value> = coords
            .iter()
            .zip(outcomes)
            .map(|((lat, lon, _), out)| match out {
                Ok(r) => serde_json::to_value(r).unwrap_or_else(|_| json!({})),
                Err(e) => json!({ "lat": lat, "lon": lon, "error": e }),
            })
            .collect();
        return Ok(json!({ "count": results.len(), "results": results }));
    }
    let lat = args
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing required number argument 'lat' (or 'points' array)".to_string())?;
    let lon = args
        .get("lon")
        .and_then(Value::as_f64)
        .ok_or_else(|| "missing required number argument 'lon'".to_string())?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(format!("coordinates ({lat}, {lon}) out of WGS84 range"));
    }
    let ts = args.get("timestamp").and_then(Value::as_i64);
    let res = engine.timezone(lat, lon, ts).map_err(|e| e.to_string())?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

fn mcp_tool_catalog() -> Value {
    let ro = json!({ "readOnlyHint": true, "idempotentHint": true, "openWorldHint": false });
    json!([
        {
            "name": "geocode_search",
            "description": "Resolve any freeform address, street intersection, APN/TMK parcel ID, landmark, POI, or typo-ridden location string into precise coordinates with explicit match_level, calibrated confidence, and token diagnostics.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Freeform location text (e.g. '4865 Mission St, San Francisco, CA 94112', 'Market and Castro SF', 'TMK 1-2-1-010:042')." },
                    "limit": { "type": "integer", "default": 5, "minimum": 1, "maximum": 25 },
                    "profile": { "type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced" },
                    "focus_lat": { "type": "number", "description": "Optional soft proximity bias latitude." },
                    "focus_lon": { "type": "number", "description": "Optional soft proximity bias longitude." },
                    "explain": { "type": "boolean", "default": false }
                },
                "required": ["query"]
            }
        },
        {
            "name": "geocode_structured",
            "description": "Geocode structured address fields (housenumber, street, unit, locality, region, postalcode, apn) with automatic messy-field recovery and explicit field_conflicts reporting.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "address": { "type": "string" },
                    "housenumber": { "type": "string" },
                    "street": { "type": "string" },
                    "unit": { "type": "string" },
                    "locality": { "type": "string" },
                    "region": { "type": "string" },
                    "postalcode": { "type": "string" },
                    "apn": { "type": "string" },
                    "profile": { "type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced" },
                    "limit": { "type": "integer", "default": 5 }
                }
            }
        },
        {
            "name": "geocode_reverse",
            "description": "Reverse-geocode a WGS84 (lat, lon) coordinate through 4 tiers: exact Parcel Polygon PIP (APN + situs), nearest rooftop Address, nearby POI/Street, and enclosing WOF admin hierarchy.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90 },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180 },
                    "radius_m": { "type": "number", "default": 2500 },
                    "limit": { "type": "integer", "default": 5 }
                },
                "required": ["lat", "lon"]
            }
        },
        {
            "name": "geocode_autocomplete",
            "description": "Sub-2ms prefix autocomplete for partial addresses, streets, cities, ZIPs, and landmarks.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prefix": { "type": "string", "description": "Partial user input (e.g. '4865 Miss', 'San Fran', 'Golden G')." },
                    "focus_lat": { "type": "number" },
                    "focus_lon": { "type": "number" },
                    "limit": { "type": "integer", "default": 5 }
                },
                "required": ["prefix"]
            }
        },
        {
            "name": "geocode_nearby",
            "description": "Relational proximity and directional search: pass a natural-language query like 'hospitals within 2km of SFO' or '200m north of Market and Castro, SF', or explicit what + anchor/lat+lon + radius_m + direction.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Natural-language spatial query (e.g. 'coffee near 4865 Mission St, SF')." },
                    "what": { "type": "string", "description": "Optional place category/brand filter (e.g. 'hospitals', 'schools', 'coffee', 'parks')." },
                    "anchor": { "type": "string", "description": "Text anchor location to resolve first." },
                    "lat": { "type": "number", "description": "Optional explicit anchor latitude." },
                    "lon": { "type": "number", "description": "Optional explicit anchor longitude." },
                    "radius_m": { "type": "number", "default": 2000 },
                    "direction": { "type": "string", "enum": ["north", "northeast", "east", "southeast", "south", "southwest", "west", "northwest"] },
                    "limit": { "type": "integer", "default": 10 }
                }
            }
        },
        {
            "name": "geocode_batch",
            "description": "Geocode up to 1,000 location strings in parallel across CPU cores in a single tool call.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "queries": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "default": 1, "minimum": 1, "maximum": 10 },
                    "profile": { "type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced" }
                },
                "required": ["queries"]
            }
        },
        {
            "name": "geocode_geoip",
            "description": "Offline sub-millisecond IPv4/IPv6 geolocation and ASN lookup (city, region, country, lat/lon, timezone, ASN/org, and RFC private/bogon detection). Pass either a single 'ip' or an 'ips' array.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ip": { "type": "string", "description": "Single IPv4 or IPv6 address (e.g. '8.8.8.8' or '2606:4700:4700::1111')." },
                    "ips": { "type": "array", "items": { "type": "string" }, "description": "Optional batch of up to 1,000 IP addresses." }
                }
            }
        },
        {
            "name": "geocode_timezone",
            "description": "Offline sub-millisecond IANA Timezone + DST + RFC 3339 local time lookup for any WGS84 (lat, lon) coordinate and optional Unix timestamp (past, present, or future). Pass either 'lat'+'lon' or a 'points' array.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lat": { "type": "number", "minimum": -90, "maximum": 90, "description": "WGS84 latitude." },
                    "lon": { "type": "number", "minimum": -180, "maximum": 180, "description": "WGS84 longitude." },
                    "timestamp": { "type": "integer", "description": "Optional Unix epoch seconds (defaults to current UTC time)." },
                    "points": {
                        "type": "array",
                        "description": "Optional batch of up to 1,000 {lat, lon, timestamp?} objects.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "lat": { "type": "number" },
                                "lon": { "type": "number" },
                                "timestamp": { "type": "integer" }
                            },
                            "required": ["lat", "lon"]
                        }
                    }
                }
            }
        },
        {
            "name": "index_info",
            "description": "Inspect loaded geographic shards, bounding boxes, mounted private overlay shards, entity/parcel counts, and ranking profiles.",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Geometry, Point};
    use texspace_index::{BuildConfig, IndexBuilder};
    use texspace_ingest::{Layer, RawEntity, Source};

    #[test]
    fn mcp_jsonrpc_initialize_list_and_call_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_mcp_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");

        let entities = vec![RawEntity {
            source: Source::Osm,
            layer: Layer::Landmark,
            source_id: "lm:ggb".to_string(),
            name: "Golden Gate Bridge".to_string(),
            shortcode: String::new(),
            lat: 37.8199,
            lon: -122.4783,
            popularity: 0.95,
            attributes: vec!["golden gate bridge".to_string()],
            parents: Vec::new(),
            geometry: Geometry::Point(Point::new(-122.4783, 37.8199)),
            point_radius_m: 300.0,
        }];
        IndexBuilder::new(BuildConfig::default())
            .build(&db, entities, Vec::new(), Vec::new())
            .unwrap();

        let engine = TexspaceEngine::open(&db).unwrap();

        // 1. initialize
        let init = handle_mcp_request(
            &engine,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "texspace");

        // 2. notifications/initialized -> None
        assert!(handle_mcp_request(
            &engine,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .is_none());

        // 3. tools/list -> 9 tools
        let list = handle_mcp_request(
            &engine,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 9);

        // 4. tools/call geocode_search
        let call = handle_mcp_request(
            &engine,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "geocode_search",
                    "arguments": { "query": "Golden Gate Bridge", "limit": 3 }
                }
            }),
        )
        .unwrap();
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(call["result"]["structuredContent"]["count"], 1);
        assert_eq!(
            call["result"]["structuredContent"]["results"][0]["match_level"],
            "poi"
        );

        // 5. tools/call index_info
        let info = handle_mcp_request(
            &engine,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "index_info", "arguments": {} }
            }),
        )
        .unwrap();
        assert_eq!(info["result"]["structuredContent"]["total_entities"], 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
