use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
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
use tokio::sync::Semaphore;
use tracing::info;

#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    pub max_batch_size: usize,
    pub max_concurrent_batches: usize,
    pub cache_seconds: u64,
}

#[derive(Clone)]
struct AppState {
    engine: Arc<TexspaceEngine>,
    max_batch_size: usize,
    batch_sem: Arc<Semaphore>,
    cache_seconds: u64,
}

type ApiError = (StatusCode, Json<Value>);

fn err_json(status: StatusCode, code: &str, message: impl Into<String>, hint: &str) -> ApiError {
    (
        status,
        Json(json!({
            "error": {
                "code": code,
                "message": message.into(),
                "hint": hint,
            }
        })),
    )
}

#[derive(Deserialize)]
struct SearchParams {
    text: String,
    #[serde(default = "default_size")]
    size: usize,
    #[serde(rename = "focus.point.lat")]
    focus_lat: Option<f64>,
    #[serde(rename = "focus.point.lon")]
    focus_lon: Option<f64>,
    /// Optional IP address (or `"auto"` for the caller's IP) used to bias search via offline GeoIP
    /// when `focus.point.lat`/`lon` are not provided.
    #[serde(rename = "focus.ip")]
    focus_ip: Option<String>,
    #[serde(rename = "boundary.rect.min_lat")]
    min_lat: Option<f64>,
    #[serde(rename = "boundary.rect.min_lon")]
    min_lon: Option<f64>,
    #[serde(rename = "boundary.rect.max_lat")]
    max_lat: Option<f64>,
    #[serde(rename = "boundary.rect.max_lon")]
    max_lon: Option<f64>,
    #[serde(default)]
    profile: Option<String>,
    /// Output format: `"pelias"` (default GeoJSON), `"compact"` (token-efficient agent JSON), or `"raw"`.
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    explain: bool,
}

#[derive(Deserialize)]
struct StructuredParams {
    address: Option<String>,
    housenumber: Option<String>,
    street: Option<String>,
    unit: Option<String>,
    neighbourhood: Option<String>,
    locality: Option<String>,
    county: Option<String>,
    region: Option<String>,
    postalcode: Option<String>,
    country: Option<String>,
    apn: Option<String>,
    #[serde(default = "default_size")]
    size: usize,
    #[serde(rename = "focus.point.lat")]
    focus_lat: Option<f64>,
    #[serde(rename = "focus.point.lon")]
    focus_lon: Option<f64>,
    #[serde(rename = "boundary.rect.min_lat")]
    min_lat: Option<f64>,
    #[serde(rename = "boundary.rect.min_lon")]
    min_lon: Option<f64>,
    #[serde(rename = "boundary.rect.max_lat")]
    max_lat: Option<f64>,
    #[serde(rename = "boundary.rect.max_lon")]
    max_lon: Option<f64>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    explain: bool,
}

#[derive(Deserialize)]
struct ReverseParams {
    #[serde(rename = "point.lat")]
    lat: f64,
    #[serde(rename = "point.lon")]
    lon: f64,
    #[serde(default = "default_size")]
    size: usize,
    #[serde(rename = "boundary.circle.radius")]
    radius_km: Option<f64>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
struct NearbyParams {
    /// Optional natural-language relational query (e.g. `"hospitals within 2km of SFO"`).
    q: Option<String>,
    what: Option<String>,
    anchor: Option<String>,
    #[serde(rename = "point.lat")]
    lat: Option<f64>,
    #[serde(rename = "point.lon")]
    lon: Option<f64>,
    radius_m: Option<f64>,
    direction: Option<String>,
    #[serde(default = "default_size")]
    size: usize,
    #[serde(rename = "focus.point.lat")]
    focus_lat: Option<f64>,
    #[serde(rename = "focus.point.lon")]
    focus_lon: Option<f64>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BatchItemInput {
    Text(String),
    Object {
        #[serde(default)]
        id: Option<String>,
        query: String,
        #[serde(default)]
        focus_lat: Option<f64>,
        #[serde(default)]
        focus_lon: Option<f64>,
    },
}

#[derive(Deserialize)]
struct BatchRequest {
    queries: Vec<BatchItemInput>,
    #[serde(default = "default_batch_limit")]
    limit: usize,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
struct GeoIpParams {
    /// IPv4 or IPv6 address to geolocate (auto-detects caller IP from headers/socket if omitted).
    ip: Option<String>,
}

#[derive(Deserialize)]
struct GeoIpBatchRequest {
    ips: Vec<String>,
}

#[derive(Deserialize)]
struct TimezoneParams {
    #[serde(alias = "point.lat")]
    lat: Option<f64>,
    #[serde(alias = "point.lon")]
    lon: Option<f64>,
    /// Optional Google-style `"lat,lon"` coordinate pair (e.g. `location=37.7749,-122.4194`).
    location: Option<String>,
    /// Optional Unix epoch seconds (defaults to current UTC time).
    timestamp: Option<i64>,
}

#[derive(Deserialize)]
struct TimezoneBatchPoint {
    #[serde(default)]
    id: Option<String>,
    lat: f64,
    lon: f64,
    #[serde(default)]
    timestamp: Option<i64>,
}

#[derive(Deserialize)]
struct TimezoneBatchRequest {
    points: Vec<TimezoneBatchPoint>,
    /// Optional default Unix epoch seconds applied when an individual point omits `timestamp`.
    #[serde(default)]
    timestamp: Option<i64>,
}

fn default_size() -> usize {
    10
}

fn default_batch_limit() -> usize {
    5
}

pub async fn run_server(
    db_path: PathBuf,
    overlays: Vec<PathBuf>,
    geoip_path: Option<PathBuf>,
    tz_path: Option<PathBuf>,
    host: &str,
    port: u16,
    cfg: ServerConfig,
) -> Result<()> {
    let mut engine = TexspaceEngine::open_with_overlays(&db_path, &overlays)?;
    if let Some(gp) = geoip_path {
        engine.attach_geoip(&gp)?;
    }
    if let Some(tp) = tz_path {
        engine.attach_timezone(&tp)?;
    }
    let max_batch_size = cfg.max_batch_size.clamp(1, 100_000);
    let max_concurrent_batches = cfg.max_concurrent_batches.clamp(1, 64);
    let state = AppState {
        engine: Arc::new(engine),
        max_batch_size,
        batch_sem: Arc::new(Semaphore::new(max_concurrent_batches)),
        cache_seconds: cfg.cache_seconds,
    };

    let app = Router::new()
        .route("/", get(demo_ui))
        .route("/demo", get(demo_ui))
        .route("/health", get(health))
        .route("/v1/meta", get(v1_meta))
        .route("/openapi.json", get(openapi_spec))
        .route("/llms.txt", get(llms_txt))
        .route("/v1/search", get(v1_search))
        .route(
            "/v1/search/structured",
            get(v1_search_structured_get).post(v1_search_structured_post),
        )
        .route("/v1/autocomplete", get(v1_autocomplete))
        .route("/v1/reverse", get(v1_reverse))
        .route("/v1/nearby", get(v1_nearby_get).post(v1_nearby_post))
        .route("/v1/batch", post(v1_batch))
        .route("/v1/geoip", get(v1_geoip))
        .route("/v1/geoip/batch", post(v1_geoip_batch))
        .route("/v1/timezone", get(v1_timezone))
        .route("/v1/timezone/batch", post(v1_timezone_batch))
        .layer(middleware::from_fn_with_state(state.clone(), cors_and_cache_layer))
        .with_state(state);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(
        %addr,
        max_batch_size,
        max_concurrent_batches,
        cache_seconds = cfg.cache_seconds,
        "listening for demo UI (/) + Pelias & agent-friendly HTTP requests (/v1/search, /v1/search/structured, /v1/reverse, /v1/autocomplete, /v1/nearby, /v1/batch, /v1/geoip, /v1/geoip/batch, /v1/timezone, /v1/timezone/batch, /v1/meta, /openapi.json, /llms.txt)"
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn demo_ui() -> Html<String> {
    let stadia_key = std::env::var("STADIA_API_KEY").unwrap_or_default();
    let escaped = serde_json::to_string(stadia_key.trim()).unwrap_or_else(|_| "\"\"".to_string());
    let html = include_str!("demo.html").replace("__STADIA_API_KEY_JSON__", &escaped);
    Html(html)
}

async fn cors_and_cache_layer(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let is_get = req.method() == Method::GET;
    let is_health = req.uri().path() == "/health";
    let is_caller_geoip = req.uri().path() == "/v1/geoip" && req.uri().query().is_none_or(|q| !q.contains("ip="));
    let is_live_tz = req.uri().path() == "/v1/timezone" && req.uri().query().is_none_or(|q| !q.contains("timestamp="));
    let mut resp = if req.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    let is_ok = resp.status().is_success();
    let h = resp.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
    if is_caller_geoip || is_live_tz {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else if is_get && !is_health && state.cache_seconds > 0 && is_ok {
        if let Ok(val) = HeaderValue::from_str(&format!(
            "public, max-age={}, stale-while-revalidate=60",
            state.cache_seconds
        )) {
            h.entry(header::CACHE_CONTROL).or_insert(val);
        }
    }
    resp
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    let meta = state.engine.metadata();
    Json(json!({
        "status": "ok",
        "engine": meta.engine,
        "version": meta.version,
        "mode": meta.mode,
        "shards": meta.shards.len(),
        "overlays": meta.overlays.len(),
        "geoip_loaded": meta.geoip.is_some(),
        "timezone_loaded": meta.timezone.is_some(),
        "osm_delta": meta.osm_delta,
        "max_batch_size": state.max_batch_size,
        "endpoints": [
            "/v1/search",
            "/v1/search/structured",
            "/v1/autocomplete",
            "/v1/reverse",
            "/v1/nearby",
            "/v1/batch",
            "/v1/geoip",
            "/v1/geoip/batch",
            "/v1/timezone",
            "/v1/timezone/batch",
            "/v1/meta",
            "/openapi.json",
            "/llms.txt"
        ]
    }))
}

async fn v1_meta(State(state): State<AppState>) -> Json<Value> {
    let meta = state.engine.metadata();
    Json(json!({
        "metadata": meta,
        "max_batch_size": state.max_batch_size,
        "formats": ["pelias", "compact", "raw"],
        "match_levels": [
            "parcel_apn",
            "parcel",
            "rooftop",
            "interpolated_building",
            "interpolated",
            "intersection",
            "poi",
            "street",
            "neighbourhood",
            "postalcode",
            "locality",
            "region",
            "fallback_postalcode",
            "fallback_locality",
            "fallback_region",
            "autocomplete"
        ],
        "agent_discovery": {
            "openapi": "/openapi.json",
            "llms_txt": "/llms.txt",
            "mcp_command": "texspace mcp --db <path>"
        }
    }))
}

fn extract_client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    for hname in ["cf-connecting-ip", "x-forwarded-for", "x-real-ip"] {
        if let Some(val) = headers.get(hname).and_then(|v| v.to_str().ok()) {
            let first = val.split(',').next().unwrap_or("").trim();
            if !first.is_empty() {
                return first.to_string();
            }
        }
    }
    peer.ip().to_string()
}

fn resolve_focus_ip(
    engine: &TexspaceEngine,
    focus_ip_param: Option<&str>,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Option<(f64, f64)> {
    let raw = focus_ip_param?.trim();
    if raw.is_empty() {
        return None;
    }
    let ip = if raw.eq_ignore_ascii_case("auto") || raw.eq_ignore_ascii_case("me") {
        extract_client_ip(headers, peer)
    } else {
        raw.to_string()
    };
    let res = engine.geoip(&ip).ok()?;
    res.lat.zip(res.lon)
}

async fn v1_search(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Json<Value>, ApiError> {
    if params.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_query",
            "query parameter 'text' must not be empty",
            "Pass ?text=4865+Mission+St+San+Francisco+CA",
        ));
    }
    let mut opts = search_params_to_opts(&params)?;
    let fmt = params.format.clone().unwrap_or_else(|| "pelias".to_string());
    let focus_ip = params.focus_ip.clone();
    let engine = state.engine.clone();
    let text = params.text;

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        if opts.focus_point.is_none() {
            opts.focus_point = resolve_focus_ip(&engine, focus_ip.as_deref(), &headers, peer);
        }
        let resp = engine.query(&text, &opts)?;
        Ok(format_search_output(&resp, &fmt))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "query_failed", e.to_string(), "Check query syntax and index health"))?;

    Ok(Json(body))
}

async fn v1_search_structured_get(
    State(state): State<AppState>,
    Query(params): Query<StructuredParams>,
) -> Result<Json<Value>, ApiError> {
    execute_structured_http(state, params).await
}

async fn v1_search_structured_post(
    State(state): State<AppState>,
    Json(params): Json<StructuredParams>,
) -> Result<Json<Value>, ApiError> {
    execute_structured_http(state, params).await
}

async fn execute_structured_http(
    state: AppState,
    params: StructuredParams,
) -> Result<Json<Value>, ApiError> {
    let profile = parse_profile_param(params.profile.as_deref())?;
    let boundary_rect = match (
        params.min_lat,
        params.min_lon,
        params.max_lat,
        params.max_lon,
    ) {
        (Some(a), Some(b), Some(c), Some(d)) => Some((a, b, c, d)),
        _ => None,
    };
    let req = StructuredQuery {
        address: params.address,
        housenumber: params.housenumber,
        street: params.street,
        unit: params.unit,
        neighbourhood: params.neighbourhood,
        locality: params.locality,
        county: params.county,
        region: params.region,
        postalcode: params.postalcode,
        country: params.country,
        apn: params.apn,
        profile,
        limit: params.size.clamp(1, 50),
        focus_point: params.focus_lat.zip(params.focus_lon),
        boundary_rect,
        explain: params.explain,
    };
    let fmt = params.format.unwrap_or_else(|| "pelias".to_string());
    let engine = state.engine.clone();

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let resp = engine.structured(&req)?;
        Ok(match fmt.to_ascii_lowercase().as_str() {
            "compact" => to_compact_structured_json(&resp),
            "raw" => serde_json::to_value(&resp)?,
            _ => to_pelias_structured_geojson(&resp),
        })
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "structured_failed", e.to_string(), "Provide at least one structured address field"))?;

    Ok(Json(body))
}

async fn v1_autocomplete(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Json<Value>, ApiError> {
    if params.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_query",
            "query parameter 'text' must not be empty",
            "Pass ?text=4865+Miss",
        ));
    }
    let mut opts = search_params_to_opts(&params)?;
    let fmt = params.format.clone().unwrap_or_else(|| "pelias".to_string());
    let focus_ip = params.focus_ip.clone();
    let engine = state.engine.clone();
    let text = params.text;

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        if opts.focus_point.is_none() {
            opts.focus_point = resolve_focus_ip(&engine, focus_ip.as_deref(), &headers, peer);
        }
        let resp = engine.autocomplete(&text, &opts)?;
        Ok(format_search_output(&resp, &fmt))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "autocomplete_failed", e.to_string(), "Check query parameters"))?;

    Ok(Json(body))
}

async fn v1_geoip(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<GeoIpParams>,
) -> Result<Json<Value>, ApiError> {
    if state.engine.geoip_metadata().is_none() {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "geoip_not_loaded",
            "no offline GeoIP database is attached to this server",
            "Build geoip.db via `python3 scripts/build_geoip.py` or start `texspace serve --geoip <path>`",
        ));
    }
    let ip = params
        .ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| extract_client_ip(&headers, peer));
    let engine = state.engine.clone();

    let res = tokio::task::spawn_blocking(move || engine.geoip(&ip))
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
        .map_err(|e| {
            err_json(
                StatusCode::BAD_REQUEST,
                "invalid_ip",
                e.to_string(),
                "Pass a valid IPv4 or IPv6 address via ?ip=8.8.8.8",
            )
        })?;

    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

async fn v1_geoip_batch(
    State(state): State<AppState>,
    Json(req): Json<GeoIpBatchRequest>,
) -> Result<Json<Value>, ApiError> {
    if state.engine.geoip_metadata().is_none() {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "geoip_not_loaded",
            "no offline GeoIP database is attached to this server",
            "Build geoip.db via `python3 scripts/build_geoip.py` or start `texspace serve --geoip <path>`",
        ));
    }
    if req.ips.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_batch",
            "batch 'ips' array must not be empty",
            "Send {\"ips\": [\"8.8.8.8\", \"1.1.1.1\"]}",
        ));
    }
    if req.ips.len() > state.max_batch_size {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "batch_too_large",
            format!(
                "batch contains {} IPs (max {} per HTTP request)",
                req.ips.len(),
                state.max_batch_size
            ),
            "Split into smaller chunks",
        ));
    }
    let engine = state.engine.clone();
    let ips = req.ips;
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let outcomes = engine.geoip_batch(&ips)?;
        let results: Vec<Value> = ips
            .iter()
            .zip(outcomes.into_iter())
            .map(|(ip, out)| match out {
                Ok(r) => serde_json::to_value(r).unwrap_or_else(|_| json!({})),
                Err(e) => json!({ "ip": ip, "error": e }),
            })
            .collect();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let qps = if elapsed_ms > 0.0 {
            (results.len() as f64) / (elapsed_ms / 1000.0)
        } else {
            0.0
        };
        Ok(json!({
            "count": results.len(),
            "total_ms": (elapsed_ms * 100.0).round() / 100.0,
            "qps": qps.round(),
            "results": results,
        }))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "geoip_batch_failed", e.to_string(), "Check IP payload"))?;

    Ok(Json(body))
}

fn parse_location_pair(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw.split(',');
    let lat = parts.next()?.trim().parse::<f64>().ok()?;
    let lon = parts.next()?.trim().parse::<f64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((lat, lon))
}

async fn v1_timezone(
    State(state): State<AppState>,
    Query(params): Query<TimezoneParams>,
) -> Result<Json<Value>, ApiError> {
    if state.engine.timezone_metadata().is_none() {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "timezone_not_loaded",
            "no offline timezone database (tz.db) is attached to this server",
            "Build tz.db via `python3 scripts/build_tz.py` or start `texspace serve --tz <path>`",
        ));
    }
    let (lat, lon) = match (params.lat, params.lon, params.location.as_deref()) {
        (Some(la), Some(lo), _) => (la, lo),
        (_, _, Some(loc)) => parse_location_pair(loc).ok_or_else(|| {
            err_json(
                StatusCode::BAD_REQUEST,
                "invalid_location",
                format!("could not parse location '{loc}' as 'lat,lon'"),
                "Pass ?lat=37.7749&lon=-122.4194 or ?location=37.7749,-122.4194",
            )
        })?,
        _ => {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "missing_coordinates",
                "timezone lookup requires 'lat'+'lon', 'point.lat'+'point.lon', or 'location=lat,lon'",
                "Pass ?lat=37.7749&lon=-122.4194&timestamp=1700000000",
            ));
        }
    };
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid_coordinates",
            format!("coordinates ({lat}, {lon}) out of WGS84 bounds"),
            "Provide lat in [-90, 90] and lon in [-180, 180]",
        ));
    }
    let ts = params.timestamp;
    let engine = state.engine.clone();
    let res = tokio::task::spawn_blocking(move || engine.timezone(lat, lon, ts))
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "timezone_failed", e.to_string(), "Check coordinates and tz.db health"))?;
    Ok(Json(serde_json::to_value(res).unwrap_or_else(|_| json!({}))))
}

async fn v1_timezone_batch(
    State(state): State<AppState>,
    Json(req): Json<TimezoneBatchRequest>,
) -> Result<Json<Value>, ApiError> {
    if state.engine.timezone_metadata().is_none() {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "timezone_not_loaded",
            "no offline timezone database (tz.db) is attached to this server",
            "Build tz.db via `python3 scripts/build_tz.py` or start `texspace serve --tz <path>`",
        ));
    }
    if req.points.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_batch",
            "batch 'points' array must not be empty",
            "Send {\"points\": [{\"lat\": 37.7749, \"lon\": -122.4194}, {\"lat\": 35.6762, \"lon\": 139.6503}]}",
        ));
    }
    if req.points.len() > state.max_batch_size {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "batch_too_large",
            format!(
                "batch contains {} points (max {} per HTTP request)",
                req.points.len(),
                state.max_batch_size
            ),
            "Split into smaller chunks",
        ));
    }
    let default_ts = req.timestamp;
    let points = req.points;
    let engine = state.engine.clone();
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let coords: Vec<(f64, f64, Option<i64>)> = points
            .iter()
            .map(|p| (p.lat, p.lon, p.timestamp.or(default_ts)))
            .collect();
        let outcomes = engine.timezone_batch(&coords)?;
        let results: Vec<Value> = points
            .iter()
            .zip(outcomes.into_iter())
            .map(|(p, out)| match out {
                Ok(r) => {
                    let mut v = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
                    if let Some(ref id_str) = p.id {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("id".to_string(), json!(id_str));
                        }
                    }
                    v
                }
                Err(e) => json!({ "id": p.id, "lat": p.lat, "lon": p.lon, "error": e }),
            })
            .collect();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let qps = if elapsed_ms > 0.0 {
            (results.len() as f64) / (elapsed_ms / 1000.0)
        } else {
            0.0
        };
        Ok(json!({
            "count": results.len(),
            "total_ms": (elapsed_ms * 100.0).round() / 100.0,
            "qps": qps.round(),
            "results": results,
        }))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "timezone_batch_failed", e.to_string(), "Check points payload"))?;
    Ok(Json(body))
}

async fn v1_reverse(
    State(state): State<AppState>,
    Query(params): Query<ReverseParams>,
) -> Result<Json<Value>, ApiError> {
    if !(-90.0..=90.0).contains(&params.lat) || !(-180.0..=180.0).contains(&params.lon) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid_coordinates",
            format!("coordinates ({}, {}) out of WGS84 bounds", params.lat, params.lon),
            "Provide point.lat in [-90, 90] and point.lon in [-180, 180]",
        ));
    }
    let opts = ReverseOptions {
        limit: params.size.clamp(1, 50),
        max_radius_m: params.radius_km.unwrap_or(2.5).clamp(0.05, 50.0) * 1000.0,
    };
    let fmt = params.format.unwrap_or_else(|| "pelias".to_string());
    let engine = state.engine.clone();
    let lat = params.lat;
    let lon = params.lon;

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let resp = engine.reverse(lat, lon, &opts)?;
        Ok(match fmt.to_ascii_lowercase().as_str() {
            "compact" => to_compact_reverse_json(&resp),
            "raw" => serde_json::to_value(&resp)?,
            _ => to_pelias_reverse_geojson(&resp),
        })
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "reverse_failed", e.to_string(), "Check coordinate parameters"))?;

    Ok(Json(body))
}

async fn v1_nearby_get(
    State(state): State<AppState>,
    Query(params): Query<NearbyParams>,
) -> Result<Json<Value>, ApiError> {
    execute_nearby_http(state, params).await
}

async fn v1_nearby_post(
    State(state): State<AppState>,
    Json(params): Json<NearbyParams>,
) -> Result<Json<Value>, ApiError> {
    execute_nearby_http(state, params).await
}

async fn execute_nearby_http(state: AppState, params: NearbyParams) -> Result<Json<Value>, ApiError> {
    let mut req = if let Some(raw_q) = params.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parse_relational_query(raw_q).ok_or_else(|| {
            err_json(
                StatusCode::BAD_REQUEST,
                "unparseable_relational_query",
                format!("could not parse relational query '{raw_q}'"),
                "Use forms like 'hospitals within 2km of SFO', 'coffee near 4865 Mission St, SF', or '200m north of Market and Castro, SF', or pass explicit 'what', 'anchor'/'point.lat'+'point.lon', and 'radius_m'",
            )
        })?
    } else {
        NearbyQuery::default()
    };

    if let Some(w) = params.what.filter(|s| !s.trim().is_empty()) {
        req.what = Some(w);
    }
    if let Some(a) = params.anchor.filter(|s| !s.trim().is_empty()) {
        req.anchor_query = Some(a);
    }
    if let Some(pt) = params.lat.zip(params.lon) {
        req.anchor_point = Some(pt);
    }
    if let Some(r) = params.radius_m {
        req.radius_m = r;
    }
    if let Some(d_str) = params.direction.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let dir = CardinalDirection::from_str(d_str).map_err(|e| {
            err_json(
                StatusCode::BAD_REQUEST,
                "invalid_direction",
                e.to_string(),
                "Use one of: north, northeast, east, southeast, south, southwest, west, northwest",
            )
        })?;
        req.direction = Some(dir);
    }
    req.limit = params.size.clamp(1, 50);
    req.focus_point = params.focus_lat.zip(params.focus_lon);

    if req.anchor_query.is_none() && req.anchor_point.is_none() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "missing_anchor",
            "nearby search requires either 'q', 'anchor', or 'point.lat'+'point.lon'",
            "Pass ?q=hospitals+within+2km+of+SFO or ?what=coffee&point.lat=37.77&point.lon=-122.42",
        ));
    }

    let fmt = params.format.unwrap_or_else(|| "pelias".to_string());
    let engine = state.engine.clone();

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let resp = engine.nearby(&req)?;
        Ok(match fmt.to_ascii_lowercase().as_str() {
            "compact" => to_compact_nearby_json(&resp),
            "raw" => serde_json::to_value(&resp)?,
            _ => to_pelias_nearby_geojson(&resp),
        })
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "nearby_failed", e.to_string(), "Verify anchor location"))?;

    Ok(Json(body))
}

async fn v1_batch(
    State(state): State<AppState>,
    Json(req): Json<BatchRequest>,
) -> Result<Json<Value>, ApiError> {
    if req.queries.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_batch",
            "batch 'queries' array must not be empty",
            "Send {\"queries\": [\"4865 Mission St, SF\", \"Pearl Harbor, HI\"], \"format\": \"compact\"}",
        ));
    }
    if req.queries.len() > state.max_batch_size {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "batch_too_large",
            format!(
                "batch contains {} queries (max {} per HTTP request)",
                req.queries.len(),
                state.max_batch_size
            ),
            "Split into smaller chunks or use the CLI `texspace batch --threads 0` for unlimited local bulk CSV/NDJSON",
        ));
    }
    let _batch_permit = tokio::time::timeout(
        Duration::from_secs(5),
        state.batch_sem.clone().acquire_owned(),
    )
    .await
    .map_err(|_| {
        err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "batch_busy",
            "server batch concurrency limit reached; retry in a moment",
            "Retry after 2 seconds or self-host locally with `texspace pull` for unlimited throughput",
        )
    })?
    .map_err(|_| {
        err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "batch_closed",
            "batch scheduler unavailable",
            "Retry request",
        )
    })?;
    let profile = parse_profile_param(req.profile.as_deref())?;
    let limit = req.limit.clamp(1, 20);
    let fmt = req.format.unwrap_or_else(|| "compact".to_string());
    let engine = state.engine.clone();

    let items: Vec<(Option<String>, String, Option<(f64, f64)>)> = req
        .queries
        .into_iter()
        .map(|it| match it {
            BatchItemInput::Text(q) => (None, q, None),
            BatchItemInput::Object {
                id,
                query,
                focus_lat,
                focus_lon,
            } => (id, query, focus_lat.zip(focus_lon)),
        })
        .collect();

    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let results: Vec<Value> = items
            .par_iter()
            .map(|(id, q, focus)| {
                let opts = QueryOptions {
                    limit,
                    focus_point: *focus,
                    profile,
                    ..QueryOptions::default()
                };
                match engine.query(q, &opts) {
                    Ok(resp) => {
                        let mut val = format_search_output(&resp, &fmt);
                        if let Some(id_str) = id {
                            if let Some(obj) = val.as_object_mut() {
                                obj.insert("id".to_string(), json!(id_str));
                            }
                        }
                        val
                    }
                    Err(e) => json!({
                        "id": id,
                        "query": q,
                        "error": e.to_string(),
                    }),
                }
            })
            .collect();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let qps = if elapsed_ms > 0.0 {
            (results.len() as f64) / (elapsed_ms / 1000.0)
        } else {
            0.0
        };
        Ok(json!({
            "count": results.len(),
            "total_ms": (elapsed_ms * 100.0).round() / 100.0,
            "qps": qps.round(),
            "results": results,
        }))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "batch_failed", e.to_string(), "Check batch payload"))?;

    Ok(Json(body))
}

async fn llms_txt(State(state): State<AppState>) -> impl IntoResponse {
    let meta = state.engine.metadata();
    let shard_names: Vec<&str> = meta.shards.iter().map(|s| s.name.as_str()).collect();
    let body = format!(
        "# texspace — Local Sub-2ms Spatial Geocoding & Search Engine\n\
         \n\
         > Pure-Rust S2 + SQLite spatial location engine implementing TEXSPACE (ACMGIS '07).\n\
         > Active mode: {} | Shards: {:?} | Entities: {} | Parcels: {} | Overlays: {}\n\
         \n\
         ## Agent Quick Start\n\
         - Prefer `?format=compact` on all endpoints to cut JSON token overhead by ~70%.\n\
         - Inspect `match_level`, `confidence`, `unmatched_tokens`, and `conflicting_tokens` before trusting a coordinate.\n\
         - Machine-readable OpenAPI 3.1 schema: `GET /openapi.json`\n\
         - Live index inventory & bounding boxes: `GET /v1/meta`\n\
         - Native stdio MCP server for Claude / Cursor / Antigravity: `texspace mcp --db <path>`\n\
         \n\
         ## Endpoints\n\
         - `GET /v1/search?text=<query>&size=5&profile=balanced&focus.ip=auto&format=compact` — Freeform geocoding (addresses, APNs/TMKs, intersections, POIs, typos, conflicting cities, optional offline GeoIP bias)\n\
         - `GET|POST /v1/search/structured` — Field-level geocoding (`housenumber`, `street`, `unit`, `locality`, `region`, `postalcode`, `apn`, `address`) with `field_conflicts`\n\
         - `GET /v1/reverse?point.lat=<lat>&point.lon=<lon>&format=compact` — 4-tier reverse geocoding (Parcel PIP -> Address -> POI/Street -> WOF hierarchy)\n\
         - `GET /v1/autocomplete?text=<prefix>&focus.point.lat=<lat>&focus.point.lon=<lon>&format=compact` — Sub-2ms incremental typeahead\n\
         - `GET|POST /v1/nearby?q=hospitals+within+2km+of+SFO&format=compact` — Relational proximity & directional search (`within 2km of`, `near`, `200m north of`)\n\
         - `POST /v1/batch` — Multi-threaded parallel bulk geocoding (up to 10,000 queries/request)\n\
         - `GET /v1/geoip?ip=<ipv4|ipv6>` — Sub-millisecond offline IPv4/IPv6 geolocation + ASN lookup (omit `ip` to geolocate caller)\n\
         - `POST /v1/geoip/batch` — Parallel bulk offline IPv4/IPv6 geolocation\n\
         - `GET /v1/timezone?lat=<lat>&lon=<lon>[&timestamp=<unix_sec>]` — Sub-millisecond offline IANA timezone + DST + local time lookup (also accepts `point.lat`/`point.lon` or Google-style `location=lat,lon`)\n\
         - `POST /v1/timezone/batch` — Parallel bulk offline IANA timezone lookup\n\
         \n\
         ## Ranking Profiles (`profile=`)\n\
         - `balanced` (default): calibrated GBDT ranker\n\
         - `delivery`: strongly favors rooftop/parcel/building pins; penalizes broad city/ZIP fallbacks\n\
         - `real_estate`: prioritizes parcel polygons and APNs/TMKs\n\
         - `consumer`: boosts popular landmarks, campuses, venues, and localities\n\
         - `emergency`: prioritizes exact intersections, addresses, and directional concordance\n\
         \n\
         ## Explicit `match_level` Semantics\n\
         - Exact precision: `parcel_apn`, `parcel`, `rooftop`, `interpolated_building`, `interpolated`, `intersection`, `poi`, `street`, `neighbourhood`, `postalcode`, `locality`, `region`\n\
         - Degraded fallback (check `unmatched_tokens` / `conflicting_tokens`): `fallback_postalcode`, `fallback_locality`, `fallback_region`\n",
        meta.mode,
        shard_names,
        meta.total_entities,
        meta.total_parcels,
        meta.overlays.len(),
    );
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
}

async fn openapi_spec() -> Json<Value> {
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "texspace Spatial Geocoding API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Pure-Rust sub-2ms Pelias-compatible and AI-agent-friendly spatial location search engine powered by TEXSPACE S2 cell-union intersections, Cadastral Parcel PIP, Building-Snapped rooftops, and calibrated GBDT ranking."
        },
        "paths": {
            "/v1/search": {
                "get": {
                    "operationId": "geocodeSearch",
                    "summary": "Freeform forward geocoding (addresses, APNs/TMKs, intersections, POIs, fuzzy typos)",
                    "parameters": [
                        {"name": "text", "in": "query", "required": true, "schema": {"type": "string"}},
                        {"name": "size", "in": "query", "schema": {"type": "integer", "default": 10, "minimum": 1, "maximum": 50}},
                        {"name": "profile", "in": "query", "schema": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced"}},
                        {"name": "format", "in": "query", "schema": {"type": "string", "enum": ["pelias", "compact", "raw"], "default": "pelias"}},
                        {"name": "explain", "in": "query", "schema": {"type": "boolean", "default": false}},
                        {"name": "focus.point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "boundary.rect.min_lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "boundary.rect.min_lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "boundary.rect.max_lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "boundary.rect.max_lon", "in": "query", "schema": {"type": "number"}}
                    ],
                    "responses": {"200": {"description": "Geocoding results"}, "400": {"description": "Structured error envelope"}}
                }
            },
            "/v1/search/structured": {
                "get": {
                    "operationId": "geocodeStructuredGet",
                    "summary": "Structured field-level geocoding with field-concordance conflict reporting",
                    "parameters": [
                        {"name": "address", "in": "query", "schema": {"type": "string"}},
                        {"name": "housenumber", "in": "query", "schema": {"type": "string"}},
                        {"name": "street", "in": "query", "schema": {"type": "string"}},
                        {"name": "unit", "in": "query", "schema": {"type": "string"}},
                        {"name": "locality", "in": "query", "schema": {"type": "string"}},
                        {"name": "region", "in": "query", "schema": {"type": "string"}},
                        {"name": "postalcode", "in": "query", "schema": {"type": "string"}},
                        {"name": "apn", "in": "query", "schema": {"type": "string"}},
                        {"name": "profile", "in": "query", "schema": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"]}},
                        {"name": "format", "in": "query", "schema": {"type": "string", "enum": ["pelias", "compact", "raw"]}},
                        {"name": "size", "in": "query", "schema": {"type": "integer", "default": 10}}
                    ],
                    "responses": {"200": {"description": "Structured geocoding results"}}
                },
                "post": {
                    "operationId": "geocodeStructuredPost",
                    "summary": "Structured field-level geocoding via JSON body",
                    "responses": {"200": {"description": "Structured geocoding results"}}
                }
            },
            "/v1/reverse": {
                "get": {
                    "operationId": "geocodeReverse",
                    "summary": "4-tier reverse geocoding (Parcel PIP -> Address -> POI/Street -> WOF Admin Hierarchy)",
                    "parameters": [
                        {"name": "point.lat", "in": "query", "required": true, "schema": {"type": "number"}},
                        {"name": "point.lon", "in": "query", "required": true, "schema": {"type": "number"}},
                        {"name": "size", "in": "query", "schema": {"type": "integer", "default": 10}},
                        {"name": "boundary.circle.radius", "in": "query", "schema": {"type": "number", "default": 2.5}},
                        {"name": "format", "in": "query", "schema": {"type": "string", "enum": ["pelias", "compact", "raw"]}}
                    ],
                    "responses": {"200": {"description": "Reverse geocoding results"}}
                }
            },
            "/v1/autocomplete": {
                "get": {
                    "operationId": "geocodeAutocomplete",
                    "summary": "Sub-2ms incremental prefix autocomplete with viewport focus bias",
                    "parameters": [
                        {"name": "text", "in": "query", "required": true, "schema": {"type": "string"}},
                        {"name": "size", "in": "query", "schema": {"type": "integer", "default": 10}},
                        {"name": "focus.point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "format", "in": "query", "schema": {"type": "string", "enum": ["pelias", "compact", "raw"]}}
                    ],
                    "responses": {"200": {"description": "Autocomplete suggestions"}}
                }
            },
            "/v1/nearby": {
                "get": {
                    "operationId": "geocodeNearby",
                    "summary": "Relational spatial proximity and directional search (e.g. 'hospitals within 2km of SFO', '200m north of Market and Castro')",
                    "parameters": [
                        {"name": "q", "in": "query", "schema": {"type": "string"}},
                        {"name": "what", "in": "query", "schema": {"type": "string"}},
                        {"name": "anchor", "in": "query", "schema": {"type": "string"}},
                        {"name": "point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "radius_m", "in": "query", "schema": {"type": "number", "default": 2000}},
                        {"name": "direction", "in": "query", "schema": {"type": "string", "enum": ["north", "northeast", "east", "southeast", "south", "southwest", "west", "northwest"]}},
                        {"name": "size", "in": "query", "schema": {"type": "integer", "default": 10}},
                        {"name": "format", "in": "query", "schema": {"type": "string", "enum": ["pelias", "compact", "raw"]}}
                    ],
                    "responses": {"200": {"description": "Nearby spatial results"}}
                }
            },
            "/v1/batch": {
                "post": {
                    "operationId": "geocodeBatch",
                    "summary": "Parallel multi-threaded bulk geocoding (up to 10,000 queries per request)",
                    "responses": {"200": {"description": "Batch results with QPS telemetry"}}
                }
            },
            "/v1/geoip": {
                "get": {
                    "operationId": "geocodeGeoIp",
                    "summary": "Sub-millisecond offline IPv4/IPv6 geolocation and ASN lookup (auto-detects caller IP if omitted)",
                    "parameters": [
                        {"name": "ip", "in": "query", "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "GeoIP location and ASN result"}}
                }
            },
            "/v1/geoip/batch": {
                "post": {
                    "operationId": "geocodeGeoIpBatch",
                    "summary": "Parallel bulk offline IPv4/IPv6 geolocation",
                    "responses": {"200": {"description": "Batch GeoIP results"}}
                }
            },
            "/v1/timezone": {
                "get": {
                    "operationId": "geocodeTimezone",
                    "summary": "Sub-millisecond offline IANA timezone, UTC/DST offset, and RFC 3339 local time lookup",
                    "parameters": [
                        {"name": "lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "location", "in": "query", "schema": {"type": "string", "description": "Optional Google-style 'lat,lon' string"}},
                        {"name": "timestamp", "in": "query", "schema": {"type": "integer", "description": "Optional Unix epoch seconds (defaults to current UTC time)"}}
                    ],
                    "responses": {"200": {"description": "IANA timezone result"}}
                }
            },
            "/v1/timezone/batch": {
                "post": {
                    "operationId": "geocodeTimezoneBatch",
                    "summary": "Parallel bulk offline IANA timezone lookup",
                    "responses": {"200": {"description": "Batch IANA timezone results"}}
                }
            },
            "/v1/meta": {
                "get": {
                    "operationId": "indexMeta",
                    "summary": "Inspect loaded shards, private overlays, bounding boxes, and supported ranking profiles",
                    "responses": {"200": {"description": "Engine metadata"}}
                }
            },
            "/llms.txt": {
                "get": {
                    "operationId": "llmsTxt",
                    "summary": "Plain-text AI agent discovery guide",
                    "responses": {"200": {"description": "Plain-text agent instructions"}}
                }
            }
        }
    }))
}

fn format_search_output(resp: &texspace_engine::SearchResponse, fmt: &str) -> Value {
    match fmt.to_ascii_lowercase().as_str() {
        "compact" => to_compact_search_json(resp),
        "raw" => serde_json::to_value(resp).unwrap_or_else(|_| to_compact_search_json(resp)),
        _ => to_pelias_geojson(resp),
    }
}

fn parse_profile_param(raw: Option<&str>) -> Result<RankingProfile, ApiError> {
    match raw {
        None => Ok(RankingProfile::Balanced),
        Some(s) => RankingProfile::from_str(s).map_err(|e| {
            err_json(
                StatusCode::BAD_REQUEST,
                "invalid_profile",
                e.to_string(),
                "Use one of: balanced, delivery, real_estate, consumer, emergency",
            )
        }),
    }
}

fn search_params_to_opts(params: &SearchParams) -> Result<QueryOptions, ApiError> {
    let profile = parse_profile_param(params.profile.as_deref())?;
    let boundary_rect = match (
        params.min_lat,
        params.min_lon,
        params.max_lat,
        params.max_lon,
    ) {
        (Some(a), Some(b), Some(c), Some(d)) => Some((a, b, c, d)),
        _ => None,
    };
    Ok(QueryOptions {
        limit: params.size.clamp(1, 50),
        focus_point: params.focus_lat.zip(params.focus_lon),
        boundary_rect,
        explain: params.explain,
        profile,
        ..QueryOptions::default()
    })
}
