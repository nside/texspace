use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
    parse_relational_query, to_compact_autocomplete_json, to_compact_nearby_json,
    to_compact_reverse_json, to_compact_search_json, to_compact_structured_json,
    to_pelias_autocomplete_geojson, to_pelias_geojson, to_pelias_nearby_geojson,
    to_pelias_reverse_geojson, to_pelias_structured_geojson, to_verify_json, CardinalDirection,
    NearbyQuery, QueryOptions, RankingProfile, ReverseOptions, SearchResponse, StructuredQuery,
    TexspaceEngine,
};
use tokio::sync::Semaphore;
use tracing::{info, warn};

#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    pub max_batch_size: usize,
    pub max_concurrent_batches: usize,
    pub cache_seconds: u64,
    pub ip_focus_default: bool,
}

/// Thread-safe hot-swappable engine handle supporting zero-downtime `SIGHUP` and file-change reloads.
struct EngineSlot {
    db_path: PathBuf,
    overlays: Vec<PathBuf>,
    geoip_path: Option<PathBuf>,
    tz_path: Option<PathBuf>,
    current: RwLock<Arc<TexspaceEngine>>,
    reload_count: AtomicU64,
    loaded_at_unix: AtomicU64,
}

impl EngineSlot {
    fn open(
        db_path: PathBuf,
        overlays: Vec<PathBuf>,
        geoip_path: Option<PathBuf>,
        tz_path: Option<PathBuf>,
    ) -> Result<Self> {
        let engine = open_configured_engine(
            &db_path,
            &overlays,
            geoip_path.as_deref(),
            tz_path.as_deref(),
        )?;
        Ok(Self {
            db_path,
            overlays,
            geoip_path,
            tz_path,
            current: RwLock::new(Arc::new(engine)),
            reload_count: AtomicU64::new(0),
            loaded_at_unix: AtomicU64::new(now_unix_secs()),
        })
    }

    #[inline]
    fn engine(&self) -> Arc<TexspaceEngine> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn reloads(&self) -> u64 {
        self.reload_count.load(Ordering::Relaxed)
    }

    fn loaded_at_unix(&self) -> u64 {
        self.loaded_at_unix.load(Ordering::Relaxed)
    }

    fn reload(&self, reason: &str) -> Result<u64> {
        let fresh = open_configured_engine(
            &self.db_path,
            &self.overlays,
            self.geoip_path.as_deref(),
            self.tz_path.as_deref(),
        )?;
        let shards = fresh.metadata().shards.len();
        {
            let mut guard = self.current.write().unwrap_or_else(|e| e.into_inner());
            *guard = Arc::new(fresh);
        }
        let n = self.reload_count.fetch_add(1, Ordering::Relaxed) + 1;
        self.loaded_at_unix
            .store(now_unix_secs(), Ordering::Relaxed);
        info!(
            reason,
            reloads = n,
            shards,
            "hot-reloaded texspace engine with zero downtime"
        );
        Ok(n)
    }

    fn watch_fingerprint(&self) -> Vec<(PathBuf, Option<(u64, u64)>)> {
        let mut paths = Vec::new();
        if self.db_path.is_dir() {
            paths.push(self.db_path.join("router.db"));
            paths.push(self.db_path.join(".texspace-manifest.json"));
            paths.push(self.db_path.join("geoip.db"));
            paths.push(self.db_path.join("tz.db"));
        } else {
            paths.push(self.db_path.clone());
            if let Some(parent) = self.db_path.parent() {
                paths.push(parent.join(".texspace-manifest.json"));
                paths.push(parent.join("geoip.db"));
                paths.push(parent.join("tz.db"));
            }
        }
        if let Some(gp) = &self.geoip_path {
            paths.push(gp.clone());
        }
        if let Some(tp) = &self.tz_path {
            paths.push(tp.clone());
        }
        for ov in &self.overlays {
            paths.push(ov.clone());
        }
        paths
            .into_iter()
            .map(|p| {
                let fp = std::fs::metadata(&p).ok().map(|m| {
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    (m.len(), mtime)
                });
                (p, fp)
            })
            .collect()
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn open_configured_engine(
    db_path: &Path,
    overlays: &[PathBuf],
    geoip_path: Option<&Path>,
    tz_path: Option<&Path>,
) -> Result<TexspaceEngine> {
    let mut engine = TexspaceEngine::open_with_overlays(db_path, overlays)?;
    if let Some(gp) = geoip_path {
        engine.attach_geoip(gp)?;
    }
    if let Some(tp) = tz_path {
        engine.attach_timezone(tp)?;
    }
    Ok(engine)
}

#[derive(Clone)]
struct AppState {
    engine_slot: Arc<EngineSlot>,
    max_batch_size: usize,
    batch_sem: Arc<Semaphore>,
    cache_seconds: u64,
    ip_focus_default: bool,
}

impl AppState {
    #[inline]
    fn engine(&self) -> Arc<TexspaceEngine> {
        self.engine_slot.engine()
    }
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
    /// Optional IP proximity bias override: `"auto"` (caller IP), `"off"`/`"none"`/`"false"`
    /// (disable default origin-IP proximity sorting), or an explicit IPv4/IPv6 address.
    /// Ignored when `focus.point.lat`/`lon` are provided.
    #[serde(rename = "focus.ip", alias = "focus_ip")]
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
    #[serde(rename = "focus.ip", alias = "focus_ip")]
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
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    explain: bool,
}

#[derive(Deserialize)]
struct VerifyParams {
    /// Freeform address string to verify & standardize (alternative to structured fields).
    text: Option<String>,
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
    #[serde(rename = "focus.point.lat")]
    focus_lat: Option<f64>,
    #[serde(rename = "focus.point.lon")]
    focus_lon: Option<f64>,
    #[serde(rename = "focus.ip", alias = "focus_ip")]
    focus_ip: Option<String>,
    #[serde(default)]
    profile: Option<String>,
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
    #[serde(rename = "focus.ip", alias = "focus_ip")]
    focus_ip: Option<String>,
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
    #[serde(default, alias = "focus.ip")]
    focus_ip: Option<String>,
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
    if crate::eval::is_txg_path(&db_path) {
        return run_txg_server(db_path, overlays, geoip_path, tz_path, host, port, cfg).await;
    }
    let engine_slot = Arc::new(EngineSlot::open(db_path, overlays, geoip_path, tz_path)?);
    let max_batch_size = cfg.max_batch_size.clamp(1, 100_000);
    let max_concurrent_batches = cfg.max_concurrent_batches.clamp(1, 64);
    let state = AppState {
        engine_slot: engine_slot.clone(),
        max_batch_size,
        batch_sem: Arc::new(Semaphore::new(max_concurrent_batches)),
        cache_seconds: cfg.cache_seconds,
        ip_focus_default: cfg.ip_focus_default,
    };

    // Spawn zero-downtime hot-reload triggers:
    // 1. Unix SIGHUP (`kill -HUP <pid>` / `systemctl reload texspace`)
    #[cfg(unix)]
    {
        let slot = engine_slot.clone();
        tokio::spawn(async move {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
                Ok(mut sig) => {
                    while sig.recv().await.is_some() {
                        let s = slot.clone();
                        match tokio::task::spawn_blocking(move || s.reload("sighup")).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => warn!(error = %e, "SIGHUP engine hot-reload failed; keeping active engine"),
                            Err(e) => warn!(error = %e, "SIGHUP reload task join failed"),
                        }
                    }
                }
                Err(e) => warn!(error = %e, "could not install SIGHUP hot-reload handler"),
            }
        });
    }

    // 2. Background manifest/router/sidecar mtime watcher (auto-reloads right after `texspace update`)
    {
        let slot = engine_slot.clone();
        tokio::spawn(async move {
            let mut last_fp = slot.watch_fingerprint();
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                let cur_fp = slot.watch_fingerprint();
                if cur_fp != last_fp {
                    // Brief settle delay so multi-file `texspace update` atomic renames complete cleanly.
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let settled_fp = slot.watch_fingerprint();
                    let s = slot.clone();
                    match tokio::task::spawn_blocking(move || s.reload("file_watch")).await {
                        Ok(Ok(_)) => last_fp = settled_fp,
                        Ok(Err(e)) => {
                            warn!(error = %e, "file-watch engine hot-reload failed; will retry on next change");
                            last_fp = settled_fp;
                        }
                        Err(e) => warn!(error = %e, "file-watch reload task join failed"),
                    }
                }
            }
        });
    }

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
        .route("/v1/verify", get(v1_verify_get).post(v1_verify_post))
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
        ip_focus_default = cfg.ip_focus_default,
        "listening for demo UI (/) + Pelias & agent-friendly HTTP requests (/v1/search, /v1/search/structured, /v1/verify, /v1/reverse, /v1/autocomplete, /v1/nearby, /v1/batch, /v1/geoip, /v1/geoip/batch, /v1/timezone, /v1/timezone/batch, /v1/meta, /openapi.json, /llms.txt; SIGHUP + auto file-watch hot-reload enabled)"
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Zero-SQLite `mmap` TXG v4 HTTP Server (`texspace serve --db <txg_dir>`)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TxgServerState {
    engine: Arc<texspace_txg::TxgLocalEngine>,
    geoip: Option<Arc<Mutex<texspace_index::GeoIpReader>>>,
    geoip_meta: Option<texspace_index::GeoIpMetadata>,
    shard_count: usize,
    format_version: u8,
    max_batch_size: usize,
    batch_sem: Arc<Semaphore>,
    cache_seconds: u64,
    ip_focus_default: bool,
}

impl TxgServerState {
    fn enrich_geoip_result(&self, mut res: texspace_index::GeoIpResult) -> texspace_index::GeoIpResult {
        if res.found && !res.is_private && res.city.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(rev) = self.engine.reverse(lat, lon, 1) {
                    if let Some(first) = rev.results.first() {
                        if res.city.is_none() {
                            res.city = first.components.locality.clone();
                        }
                        if res.region.is_none() {
                            res.region = first.components.region.clone();
                        }
                        if res.postcode.is_none() {
                            res.postcode = first.components.postcode.clone();
                        }
                        res.label = texspace_index::format_geoip_label(
                            res.city.as_deref(),
                            res.region.as_deref(),
                            res.country_name.as_deref(),
                            res.country_code.as_deref(),
                        );
                    }
                }
            }
        }
        if res.found && !res.is_private && res.timezone.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(tz) = self.engine.timezone(lat, lon, None) {
                    res.timezone = Some(tz.tzid);
                }
            }
        }
        res
    }

    fn geoip_lookup(&self, ip: &str) -> Result<texspace_index::GeoIpResult> {
        let Some(ref reader_mu) = self.geoip else {
            anyhow::bail!("no GeoIP database loaded");
        };
        let res = {
            let guard = reader_mu.lock().unwrap_or_else(|e| e.into_inner());
            guard.lookup(ip)?
        };
        Ok(self.enrich_geoip_result(res))
    }

    fn resolve_focus(
        &self,
        explicit_point: Option<(f64, f64)>,
        focus_ip_param: Option<&str>,
        headers: &HeaderMap,
        peer: SocketAddr,
    ) -> ResolvedFocus {
        let geoip_loaded = self.geoip.is_some();
        resolve_effective_focus_with_lookup(
            explicit_point,
            focus_ip_param,
            self.ip_focus_default,
            geoip_loaded,
            headers,
            peer,
            |ip| {
                let reader_mu = self.geoip.as_ref()?;
                let guard = reader_mu.lock().unwrap_or_else(|e| e.into_inner());
                guard.lookup(ip).ok().and_then(|r| r.lat.zip(r.lon))
            },
        )
    }
}

#[inline]
fn round2_ms(ms: f64) -> f64 {
    (ms * 100.0).round() / 100.0
}

fn txg_hits_to_pelias_geojson(query: &str, hits: &[texspace_txg::TxgHit]) -> Value {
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

fn format_txg_search_output(
    resp: &texspace_txg::TxgSearchResponse,
    fmt: Option<&str>,
    elapsed_ms: f64,
) -> Value {
    match fmt.unwrap_or("pelias") {
        "compact" | "raw" => {
            let mut v = serde_json::to_value(resp).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ms".to_string(), json!(round2_ms(elapsed_ms)));
            }
            v
        }
        _ => txg_hits_to_pelias_geojson(&resp.query, &resp.results),
    }
}

fn format_txg_reverse_output(
    resp: &texspace_txg::TxgReverseResponse,
    fmt: Option<&str>,
    elapsed_ms: f64,
) -> Value {
    match fmt.unwrap_or("pelias") {
        "compact" | "raw" => {
            let mut v = serde_json::to_value(resp).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ms".to_string(), json!(round2_ms(elapsed_ms)));
                obj.insert("point".to_string(), json!({ "lat": resp.lat, "lon": resp.lon }));
            }
            v
        }
        _ => {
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
    }
}

fn format_txg_nearby_output(
    resp: &texspace_txg::TxgNearbyResponse,
    fmt: Option<&str>,
    elapsed_ms: f64,
) -> Value {
    match fmt.unwrap_or("pelias") {
        "compact" | "raw" => {
            let mut v = serde_json::to_value(resp).unwrap_or_else(|_| json!({}));
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ms".to_string(), json!(round2_ms(elapsed_ms)));
            }
            v
        }
        _ => {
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
    }
}

async fn txg_cors_and_cache_layer(
    State(state): State<TxgServerState>,
    req: Request,
    next: Next,
) -> Response {
    let is_get = req.method() == Method::GET;
    let is_health = req.uri().path() == "/health";
    let is_caller_geoip =
        req.uri().path() == "/v1/geoip" && req.uri().query().is_none_or(|q| !q.contains("ip="));
    let is_live_tz =
        req.uri().path() == "/v1/timezone" && req.uri().query().is_none_or(|q| !q.contains("timestamp="));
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
    h.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("X-Texspace-Focus"),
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

async fn txg_llms_txt(State(st): State<TxgServerState>) -> impl IntoResponse {
    let body = format!(
        "# texspace ({} | mode: txg_mmap v{} | shards: {} | ip_focus_default: {})\n\nEndpoints:\n- GET /health\n- GET /v1/meta\n- GET /openapi.json\n- GET /v1/search?text=<query>&format=compact\n- GET|POST /v1/search/structured\n- GET|POST /v1/verify?text=<address>\n- GET /v1/autocomplete?text=<prefix>\n- GET /v1/reverse?point.lat=<lat>&point.lon=<lon>&format=compact\n- GET|POST /v1/nearby?q=<query>\n- POST /v1/batch\n- GET /v1/geoip?ip=<ipv4|ipv6>\n- POST /v1/geoip/batch\n- GET /v1/timezone?lat=<lat>&lon=<lon>\n- POST /v1/timezone/batch\n",
        env!("CARGO_PKG_VERSION"),
        st.format_version,
        st.shard_count,
        st.ip_focus_default,
    );
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"))],
        body,
    )
}

fn build_txg_router(state: TxgServerState) -> Router {
    Router::new()
        .route("/", get(demo_ui))
        .route("/demo", get(demo_ui))
        .route("/health", get(txg_health))
        .route("/v1/meta", get(txg_v1_meta))
        .route("/openapi.json", get(openapi_spec))
        .route("/llms.txt", get(txg_llms_txt))
        .route("/v1/search", get(txg_v1_search))
        .route(
            "/v1/search/structured",
            get(txg_v1_structured_get).post(txg_v1_structured_post),
        )
        .route("/v1/verify", get(txg_v1_verify_get).post(txg_v1_verify_post))
        .route("/v1/autocomplete", get(txg_v1_autocomplete))
        .route("/v1/reverse", get(txg_v1_reverse))
        .route("/v1/nearby", get(txg_v1_nearby_get).post(txg_v1_nearby_post))
        .route("/v1/batch", post(txg_v1_batch))
        .route("/v1/geoip", get(txg_v1_geoip))
        .route("/v1/geoip/batch", post(txg_v1_geoip_batch))
        .route("/v1/timezone", get(txg_v1_timezone))
        .route("/v1/timezone/batch", post(txg_v1_timezone_batch))
        .layer(middleware::from_fn_with_state(state.clone(), txg_cors_and_cache_layer))
        .with_state(state)
}

async fn run_txg_server(
    txg_path: PathBuf,
    overlays: Vec<PathBuf>,
    geoip_path: Option<PathBuf>,
    tz_path: Option<PathBuf>,
    host: &str,
    port: u16,
    cfg: ServerConfig,
) -> Result<()> {
    let ov_strs: Vec<String> = overlays
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let tz_str = tz_path.map(|p| p.to_string_lossy().into_owned());
    let engine = texspace_txg::TxgLocalEngine::open(&txg_path)?
        .with_overlays(ov_strs)
        .with_tz_path(tz_str);
    let (shard_count, format_version) = engine.warm_router()?;

    let resolved_geoip_path = match geoip_path {
        Some(p) => Some(p),
        None => {
            let candidate = if txg_path.is_dir() {
                txg_path.join("geoip.db")
            } else {
                txg_path
                    .parent()
                    .map(|p| p.join("geoip.db"))
                    .unwrap_or_else(|| PathBuf::from("geoip.db"))
            };
            candidate.exists().then_some(candidate)
        }
    };
    let (geoip, geoip_meta) = match resolved_geoip_path {
        Some(gp) => {
            let reader = texspace_index::GeoIpReader::open(&gp)?;
            let meta = reader.metadata();
            (Some(Arc::new(Mutex::new(reader))), Some(meta))
        }
        None => (None, None),
    };

    let max_batch_size = cfg.max_batch_size.clamp(1, 100_000);
    let max_concurrent_batches = cfg.max_concurrent_batches.clamp(1, 64);
    let state = TxgServerState {
        engine: Arc::new(engine),
        geoip,
        geoip_meta,
        shard_count,
        format_version,
        max_batch_size,
        batch_sem: Arc::new(Semaphore::new(max_concurrent_batches)),
        cache_seconds: cfg.cache_seconds,
        ip_focus_default: cfg.ip_focus_default,
    };

    let geoip_loaded = state.geoip.is_some();
    let tz_loaded = state.engine.has_timezone();
    let app = build_txg_router(state);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(
        %addr,
        txg = %txg_path.display(),
        shards = shard_count,
        txg_version = format_version,
        geoip_loaded,
        tz_loaded,
        ip_focus_default = cfg.ip_focus_default,
        "listening in zero-SQLite mmap TXG mode (/, /health, /v1/meta, /openapi.json, /llms.txt, /v1/search, /v1/search/structured, /v1/verify, /v1/autocomplete, /v1/reverse, /v1/nearby, /v1/batch, /v1/geoip, /v1/geoip/batch, /v1/timezone, /v1/timezone/batch)"
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

async fn txg_health(State(st): State<TxgServerState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "engine": "texspace",
        "version": env!("CARGO_PKG_VERSION"),
        "mode": "txg_mmap",
        "backend": "txg_mmap",
        "txg_version": st.format_version,
        "shards": st.shard_count,
        "geoip_loaded": st.geoip.is_some(),
        "ip_focus_default": st.ip_focus_default,
        "ip_focus_active": st.ip_focus_default && st.geoip.is_some(),
        "timezone_loaded": st.engine.has_timezone(),
        "cached_blocks": st.engine.shared_cache().cached_blocks(),
        "max_batch_size": st.max_batch_size,
        "endpoints": [
            "/v1/search",
            "/v1/search/structured",
            "/v1/verify",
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
        ],
    }))
}

async fn txg_v1_meta(State(st): State<TxgServerState>) -> Json<Value> {
    Json(json!({
        "engine": "texspace",
        "version": env!("CARGO_PKG_VERSION"),
        "mode": "txg_mmap",
        "txg_version": st.format_version,
        "shards_count": st.shard_count,
        "geoip_loaded": st.geoip.is_some(),
        "geoip": st.geoip_meta,
        "ip_focus_default": st.ip_focus_default,
        "ip_focus_active": st.ip_focus_default && st.geoip.is_some(),
        "timezone_loaded": st.engine.has_timezone(),
        "cached_blocks": st.engine.shared_cache().cached_blocks(),
        "max_batch_size": st.max_batch_size,
        "formats": ["pelias", "compact", "raw"],
    }))
}

async fn txg_v1_search(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(p): Query<SearchParams>,
) -> Result<Response, ApiError> {
    if p.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_query",
            "query parameter 'text' must not be empty",
            "Pass ?text=4865+Mission+St+San+Francisco+CA",
        ));
    }
    let explicit_focus = p.focus_lat.zip(p.focus_lon);
    let focus_ip = p.focus_ip;
    let limit = p.size.clamp(1, 50);
    let text = p.text;
    let fmt = p.format;
    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let resolved = st.resolve_focus(explicit_focus, focus_ip.as_deref(), &headers, peer);
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: resolved.point.map(|(la, _)| la),
            focus_lon: resolved.point.map(|(_, lo)| lo),
        };
        let resp = st.engine.search(&text, &opts)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((format_txg_search_output(&resp, fmt.as_deref(), elapsed_ms), resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "SEARCH_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn txg_v1_structured_get(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(p): Query<StructuredParams>,
) -> Result<Response, ApiError> {
    txg_execute_structured(st, peer, headers, p).await
}

async fn txg_v1_structured_post(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(p): Json<StructuredParams>,
) -> Result<Response, ApiError> {
    txg_execute_structured(st, peer, headers, p).await
}

async fn txg_execute_structured(
    st: TxgServerState,
    peer: SocketAddr,
    headers: HeaderMap,
    p: StructuredParams,
) -> Result<Response, ApiError> {
    let sq = texspace_txg::TxgStructuredQuery {
        housenumber: p.housenumber,
        street: p.street.or(p.address),
        unit: p.unit,
        neighbourhood: p.neighbourhood,
        locality: p.locality,
        county: p.county,
        region: p.region,
        postcode: p.postalcode,
        country: p.country,
    };
    let explicit_focus = p.focus_lat.zip(p.focus_lon);
    let focus_ip = p.focus_ip;
    let limit = p.size.clamp(1, 50);
    let fmt = p.format;
    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let resolved = st.resolve_focus(explicit_focus, focus_ip.as_deref(), &headers, peer);
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: resolved.point.map(|(la, _)| la),
            focus_lon: resolved.point.map(|(_, lo)| lo),
        };
        let resp = st.engine.structured(&sq, &opts)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let val = match fmt.as_deref().unwrap_or("pelias") {
            "compact" | "raw" => {
                let mut v = serde_json::to_value(&resp).unwrap_or_else(|_| json!({}));
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("ms".to_string(), json!(round2_ms(elapsed_ms)));
                }
                v
            }
            _ => {
                let hits: Vec<texspace_txg::TxgHit> =
                    resp.results.iter().map(|s| s.hit.clone()).collect();
                txg_hits_to_pelias_geojson(&resp.composed_query, &hits)
            }
        };
        Ok((val, resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "STRUCTURED_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn txg_v1_verify_get(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(p): Query<VerifyParams>,
) -> Result<Response, ApiError> {
    txg_execute_verify(st, peer, headers, p).await
}

async fn txg_v1_verify_post(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(p): Json<VerifyParams>,
) -> Result<Response, ApiError> {
    txg_execute_verify(st, peer, headers, p).await
}

async fn txg_execute_verify(
    st: TxgServerState,
    peer: SocketAddr,
    headers: HeaderMap,
    p: VerifyParams,
) -> Result<Response, ApiError> {
    let text = p
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let mut parts: Vec<String> = Vec::new();
            if let Some(a) = p.address.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                parts.push(a.to_string());
            } else {
                let mut line1 = String::new();
                if let Some(hn) = p.housenumber.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    line1.push_str(hn);
                }
                if let Some(st_name) = p.street.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !line1.is_empty() {
                        line1.push(' ');
                    }
                    line1.push_str(st_name);
                }
                if let Some(u) = p.unit.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if !line1.is_empty() {
                        line1.push(' ');
                    }
                    line1.push_str(u);
                }
                if !line1.is_empty() {
                    parts.push(line1);
                }
            }
            for f in [
                p.neighbourhood.as_deref(),
                p.locality.as_deref(),
                p.county.as_deref(),
                p.region.as_deref(),
                p.postalcode.as_deref(),
                p.country.as_deref(),
                p.apn.as_deref(),
            ] {
                if let Some(v) = f.map(str::trim).filter(|s| !s.is_empty()) {
                    parts.push(v.to_string());
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(", "))
            }
        });
    let Some(text) = text else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_verify_request",
            "pass 'text' or at least one structured address field (street, housenumber, locality, postalcode, apn)",
            "Example: GET /v1/verify?text=1735+Market+St+Floor+52+Philadelphia+PA+19103",
        ));
    };
    let explicit_focus = p.focus_lat.zip(p.focus_lon);
    let focus_ip = p.focus_ip;
    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let resolved = st.resolve_focus(explicit_focus, focus_ip.as_deref(), &headers, peer);
        let opts = texspace_txg::TxgQueryOptions {
            limit: 5,
            focus_lat: resolved.point.map(|(la, _)| la),
            focus_lon: resolved.point.map(|(_, lo)| lo),
        };
        let resp = st.engine.verify(&text, &opts)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut val = serde_json::to_value(&resp).unwrap_or_else(|_| json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ms".to_string(), json!(round2_ms(elapsed_ms)));
            if let (Some(lat), Some(lon)) = (resp.lat, resp.lon) {
                obj.insert("coordinates".to_string(), json!({ "lat": lat, "lon": lon }));
            }
        }
        Ok((val, resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "VERIFY_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn txg_v1_autocomplete(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(p): Query<SearchParams>,
) -> Result<Response, ApiError> {
    if p.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_query",
            "query parameter 'text' must not be empty",
            "Pass ?text=4865+Miss",
        ));
    }
    let explicit_focus = p.focus_lat.zip(p.focus_lon);
    let focus_ip = p.focus_ip;
    let limit = p.size.clamp(1, 25);
    let text = p.text;
    let fmt = p.format;
    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let resolved = st.resolve_focus(explicit_focus, focus_ip.as_deref(), &headers, peer);
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: resolved.point.map(|(la, _)| la),
            focus_lon: resolved.point.map(|(_, lo)| lo),
        };
        let resp = st.engine.autocomplete(&text, &opts)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((format_txg_search_output(&resp, fmt.as_deref(), elapsed_ms), resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "AUTOCOMPLETE_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn txg_v1_reverse(
    State(st): State<TxgServerState>,
    Query(p): Query<ReverseParams>,
) -> Result<Json<Value>, ApiError> {
    if !(-90.0..=90.0).contains(&p.lat) || !(-180.0..=180.0).contains(&p.lon) {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "invalid_coordinates",
            format!("coordinates ({}, {}) out of WGS84 bounds", p.lat, p.lon),
            "Provide point.lat in [-90, 90] and point.lon in [-180, 180]",
        ));
    }
    let engine = st.engine.clone();
    let limit = p.size.clamp(1, 25);
    let fmt = p.format;
    let (resp, elapsed_ms) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let t0 = Instant::now();
        let r = engine.reverse(p.lat, p.lon, limit)?;
        Ok((r, t0.elapsed().as_secs_f64() * 1000.0))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "REVERSE_ERROR", e.to_string(), ""))?;
    Ok(Json(format_txg_reverse_output(&resp, fmt.as_deref(), elapsed_ms)))
}

async fn txg_v1_nearby_get(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(p): Query<NearbyParams>,
) -> Result<Response, ApiError> {
    txg_execute_nearby(st, peer, headers, p).await
}

async fn txg_v1_nearby_post(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(p): Json<NearbyParams>,
) -> Result<Response, ApiError> {
    txg_execute_nearby(st, peer, headers, p).await
}

async fn txg_execute_nearby(
    st: TxgServerState,
    peer: SocketAddr,
    headers: HeaderMap,
    p: NearbyParams,
) -> Result<Response, ApiError> {
    let query = p.q.or(p.anchor);
    if query.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_none()
        && p.lat.zip(p.lon).is_none()
    {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "missing_anchor",
            "nearby search requires either 'q', 'anchor', or 'point.lat'+'point.lon'",
            "Pass ?q=hospitals+within+2km+of+SFO or ?what=coffee&point.lat=37.77&point.lon=-122.42",
        ));
    }
    let explicit_focus = p.focus_lat.zip(p.focus_lon);
    let focus_ip = p.focus_ip;
    let fmt = p.format;
    let mut req = texspace_txg::TxgNearbyRequest {
        query,
        category: p.what,
        lat: p.lat,
        lon: p.lon,
        radius_m: p.radius_m.unwrap_or(2_000.0),
        limit: p.size.clamp(1, 50),
        include_planet: true,
        include_overlays: true,
        focus_lat: p.focus_lat,
        focus_lon: p.focus_lon,
        direction: p.direction,
    };
    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let resolved = if req.lat.is_some() && req.lon.is_some() {
            ResolvedFocus {
                point: explicit_focus,
                source: if explicit_focus.is_some() {
                    FocusSource::ExplicitPoint
                } else {
                    FocusSource::None
                },
            }
        } else {
            st.resolve_focus(explicit_focus, focus_ip.as_deref(), &headers, peer)
        };
        req.focus_lat = resolved.point.map(|(la, _)| la);
        req.focus_lon = resolved.point.map(|(_, lo)| lo);
        let resp = st.engine.nearby(&req)?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok((format_txg_nearby_output(&resp, fmt.as_deref(), elapsed_ms), resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "NEARBY_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn txg_v1_geoip(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<GeoIpParams>,
) -> Result<Json<Value>, ApiError> {
    if st.geoip.is_none() {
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
    let res = tokio::task::spawn_blocking(move || st.geoip_lookup(&ip))
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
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

async fn txg_v1_geoip_batch(
    State(st): State<TxgServerState>,
    Json(req): Json<GeoIpBatchRequest>,
) -> Result<Json<Value>, ApiError> {
    if st.geoip.is_none() {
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
    if req.ips.len() > st.max_batch_size {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "batch_too_large",
            format!(
                "batch contains {} IPs (max {} per HTTP request)",
                req.ips.len(),
                st.max_batch_size
            ),
            "Split into smaller chunks",
        ));
    }
    let ips = req.ips;
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let raw_outcomes: Vec<Result<texspace_index::GeoIpResult, String>> = {
            let reader_mu = st
                .geoip
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no GeoIP database loaded"))?;
            let guard = reader_mu.lock().unwrap_or_else(|e| e.into_inner());
            ips.iter()
                .map(|ip| guard.lookup(ip).map_err(|e| e.to_string()))
                .collect()
        };
        let results: Vec<Value> = ips
            .par_iter()
            .zip(raw_outcomes.into_par_iter())
            .map(|(ip, out)| match out {
                Ok(r) => serde_json::to_value(st.enrich_geoip_result(r)).unwrap_or_else(|_| json!({})),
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
            "total_ms": round2_ms(elapsed_ms),
            "qps": qps.round(),
            "results": results,
        }))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "geoip_batch_failed", e.to_string(), "Check IP payload"))?;
    Ok(Json(body))
}

async fn txg_v1_timezone(
    State(st): State<TxgServerState>,
    Query(p): Query<TimezoneParams>,
) -> Result<Json<Value>, ApiError> {
    let (lat, lon) = match (p.lat, p.lon, p.location.as_deref()) {
        (Some(la), Some(lo), _) => (la, lo),
        (_, _, Some(loc)) => {
            let parts: Vec<&str> = loc.split(',').collect();
            if parts.len() != 2 {
                return Err(err_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_location",
                    "location must be 'lat,lon'",
                    "Pass ?location=37.7749,-122.4194 or ?lat=37.7749&lon=-122.4194",
                ));
            }
            let la: f64 = parts[0].trim().parse().map_err(|_| {
                err_json(StatusCode::BAD_REQUEST, "invalid_lat", "invalid latitude", "")
            })?;
            let lo: f64 = parts[1].trim().parse().map_err(|_| {
                err_json(StatusCode::BAD_REQUEST, "invalid_lon", "invalid longitude", "")
            })?;
            (la, lo)
        }
        _ => {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "missing_coordinates",
                "pass lat & lon or location=lat,lon",
                "Example: /v1/timezone?location=37.7749,-122.4194",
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
    let engine = st.engine.clone();
    let ts = p.timestamp;
    let resp = tokio::task::spawn_blocking(move || engine.timezone(lat, lon, ts))
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
        .map_err(|e| err_json(StatusCode::SERVICE_UNAVAILABLE, "TIMEZONE_UNAVAILABLE", e.to_string(), "Place tz.txg in the TXG directory or pass --tz"))?;
    Ok(Json(serde_json::to_value(resp).unwrap_or_else(|_| json!({}))))
}

async fn txg_v1_timezone_batch(
    State(st): State<TxgServerState>,
    Json(body): Json<TimezoneBatchRequest>,
) -> Result<Json<Value>, ApiError> {
    if body.points.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_batch",
            "batch 'points' array must not be empty",
            "Send {\"points\": [{\"lat\": 37.7749, \"lon\": -122.4194}]}",
        ));
    }
    if body.points.len() > st.max_batch_size {
        return Err(err_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            "BATCH_TOO_LARGE",
            format!("batch exceeds max size {}", st.max_batch_size),
            "split into smaller batches",
        ));
    }
    let engine = st.engine.clone();
    let default_ts = body.timestamp;
    let points = body.points;
    let (out, elapsed_ms) = tokio::task::spawn_blocking(move || {
        let t0 = Instant::now();
        let results = points
            .par_iter()
            .map(|pt| match engine.timezone(pt.lat, pt.lon, pt.timestamp.or(default_ts)) {
                Ok(tz) => {
                    let mut v = serde_json::to_value(&tz).unwrap_or_else(|_| json!({}));
                    if let Some(ref id_str) = pt.id {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("id".to_string(), json!(id_str));
                        }
                    }
                    v
                }
                Err(e) => json!({ "id": pt.id, "lat": pt.lat, "lon": pt.lon, "error": e.to_string() }),
            })
            .collect::<Vec<_>>();
        (results, t0.elapsed().as_secs_f64() * 1000.0)
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?;
    let qps = if elapsed_ms > 0.0 {
        (out.len() as f64) / (elapsed_ms / 1000.0)
    } else {
        0.0
    };
    Ok(Json(json!({
        "count": out.len(),
        "total_ms": round2_ms(elapsed_ms),
        "qps": qps.round(),
        "results": out,
    })))
}

async fn txg_v1_batch(
    State(st): State<TxgServerState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<BatchRequest>,
) -> Result<Response, ApiError> {
    if body.queries.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_batch",
            "batch 'queries' array must not be empty",
            "Send {\"queries\": [\"4865 Mission St, SF\", \"Pearl Harbor, HI\"], \"format\": \"compact\"}",
        ));
    }
    if body.queries.len() > st.max_batch_size {
        return Err(err_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            "BATCH_TOO_LARGE",
            format!("batch exceeds max size {}", st.max_batch_size),
            "split into smaller batches",
        ));
    }
    let _permit = st
        .batch_sem
        .clone()
        .try_acquire_owned()
        .map_err(|_| err_json(StatusCode::TOO_MANY_REQUESTS, "BATCH_BUSY", "too many concurrent batches", "retry shortly"))?;
    let limit = body.limit.clamp(1, 25);
    let items = body.queries;
    let fmt = body.format;
    let focus_ip = body.focus_ip;
    let (out, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let any_unfocused = items.iter().any(|item| match item {
            BatchItemInput::Text(_) => true,
            BatchItemInput::Object { focus_lat, focus_lon, .. } => focus_lat.is_none() || focus_lon.is_none(),
        });
        let batch_focus = if any_unfocused {
            st.resolve_focus(None, focus_ip.as_deref(), &headers, peer)
        } else {
            ResolvedFocus {
                point: None,
                source: FocusSource::ExplicitPoint,
            }
        };
        let results: Vec<Value> = items
            .par_iter()
            .map_init(
                || st.engine.make_cache(),
                |cache, item| {
                    let (id, q, fla, flo) = match item {
                        BatchItemInput::Text(s) => (None, s.as_str(), None, None),
                        BatchItemInput::Object {
                            id,
                            query,
                            focus_lat,
                            focus_lon,
                        } => (id.as_deref(), query.as_str(), *focus_lat, *focus_lon),
                    };
                    let eff_focus = fla.zip(flo).or(batch_focus.point);
                    let item_opts = texspace_txg::TxgQueryOptions {
                        limit,
                        focus_lat: eff_focus.map(|(la, _)| la),
                        focus_lon: eff_focus.map(|(_, lo)| lo),
                    };
                    let res = st.engine.search_with_cache(cache, q, &item_opts).ok();
                    if fmt.as_deref() == Some("pelias") {
                        json!({
                            "id": id,
                            "query": q,
                            "response": res.map(|r| txg_hits_to_pelias_geojson(&r.query, &r.results)),
                        })
                    } else {
                        json!({
                            "id": id,
                            "query": q,
                            "results": res.map(|r| r.results).unwrap_or_default(),
                        })
                    }
                },
            )
            .collect();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let qps = if elapsed_ms > 0.0 {
            (results.len() as f64) / (elapsed_ms / 1000.0)
        } else {
            0.0
        };
        Ok((
            json!({
                "count": results.len(),
                "total_ms": round2_ms(elapsed_ms),
                "qps": qps.round(),
                "results": results,
            }),
            batch_focus,
        ))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "JOIN_ERROR", e.to_string(), ""))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "BATCH_ERROR", e.to_string(), ""))?;
    Ok(json_with_focus_headers(out, resolved_focus))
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
    h.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("X-Texspace-Focus"),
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
    let meta = state.engine().metadata();
    Json(json!({
        "status": "ok",
        "engine": meta.engine,
        "version": meta.version,
        "mode": meta.mode,
        "shards": meta.shards.len(),
        "overlays": meta.overlays.len(),
        "geoip_loaded": meta.geoip.is_some(),
        "ip_focus_default": state.ip_focus_default,
        "ip_focus_active": state.ip_focus_default && meta.geoip.is_some(),
        "timezone_loaded": meta.timezone.is_some(),
        "osm_delta": meta.osm_delta,
        "reloads": state.engine_slot.reloads(),
        "loaded_at_unix": state.engine_slot.loaded_at_unix(),
        "max_batch_size": state.max_batch_size,
        "endpoints": [
            "/v1/search",
            "/v1/search/structured",
            "/v1/verify",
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
    let meta = state.engine().metadata();
    Json(json!({
        "metadata": meta,
        "max_batch_size": state.max_batch_size,
        "ip_focus_default": state.ip_focus_default,
        "ip_focus_active": state.ip_focus_default && meta.geoip.is_some(),
        "reloads": state.engine_slot.reloads(),
        "loaded_at_unix": state.engine_slot.loaded_at_unix(),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusSource {
    None,
    ExplicitPoint,
    ExplicitIp,
    OriginIp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedFocus {
    point: Option<(f64, f64)>,
    source: FocusSource,
}

impl ResolvedFocus {
    fn header_value(&self) -> &'static str {
        match (self.source, self.point.is_some()) {
            (FocusSource::ExplicitPoint, _) => "point",
            (FocusSource::ExplicitIp, true) => "ip",
            (FocusSource::ExplicitIp, false) => "ip-unresolved",
            (FocusSource::OriginIp, true) => "origin-ip",
            (FocusSource::OriginIp, false) => "origin-ip-unresolved",
            (FocusSource::None, _) => "none",
        }
    }
}

fn is_ip_focus_disabled_param(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "off" | "none" | "false" | "0" | "no"
    )
}

fn is_ip_focus_auto_param(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "auto" | "me" | "true" | "1" | "yes"
    )
}

fn resolve_effective_focus_with_lookup<F>(
    explicit_point: Option<(f64, f64)>,
    focus_ip_param: Option<&str>,
    default_ip_focus: bool,
    geoip_loaded: bool,
    headers: &HeaderMap,
    peer: SocketAddr,
    mut lookup_ip: F,
) -> ResolvedFocus
where
    F: FnMut(&str) -> Option<(f64, f64)>,
{
    if explicit_point.is_some() {
        return ResolvedFocus {
            point: explicit_point,
            source: FocusSource::ExplicitPoint,
        };
    }

    let trimmed = focus_ip_param.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        Some(raw) if is_ip_focus_disabled_param(raw) => ResolvedFocus {
            point: None,
            source: FocusSource::None,
        },
        Some(raw) if is_ip_focus_auto_param(raw) => {
            let pt = if geoip_loaded {
                let ip = extract_client_ip(headers, peer);
                lookup_ip(&ip)
            } else {
                None
            };
            ResolvedFocus {
                point: pt,
                source: FocusSource::OriginIp,
            }
        }
        Some(explicit_ip) => {
            let pt = if geoip_loaded {
                lookup_ip(explicit_ip)
            } else {
                None
            };
            ResolvedFocus {
                point: pt,
                source: FocusSource::ExplicitIp,
            }
        }
        None => {
            if default_ip_focus && geoip_loaded {
                let ip = extract_client_ip(headers, peer);
                let pt = lookup_ip(&ip);
                ResolvedFocus {
                    point: pt,
                    source: FocusSource::OriginIp,
                }
            } else {
                ResolvedFocus {
                    point: None,
                    source: FocusSource::None,
                }
            }
        }
    }
}

fn resolve_effective_focus(
    engine: &TexspaceEngine,
    explicit_point: Option<(f64, f64)>,
    focus_ip_param: Option<&str>,
    default_ip_focus: bool,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> ResolvedFocus {
    let geoip_loaded = engine.geoip_metadata().is_some();
    resolve_effective_focus_with_lookup(
        explicit_point,
        focus_ip_param,
        default_ip_focus,
        geoip_loaded,
        headers,
        peer,
        |ip| engine.geoip(ip).ok().and_then(|res| res.lat.zip(res.lon)),
    )
}

fn json_with_focus_headers(body: Value, resolved: ResolvedFocus) -> Response {
    let mut resp = Json(body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::HeaderName::from_static("x-texspace-focus"),
        HeaderValue::from_static(resolved.header_value()),
    );
    if resolved.source == FocusSource::OriginIp {
        // Prevent shared CDN/proxy caches from serving one caller's IP-localized ordering to another.
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        h.insert(
            header::VARY,
            HeaderValue::from_static("CF-Connecting-IP, X-Forwarded-For, X-Real-IP"),
        );
    }
    resp
}

async fn v1_search(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Response, ApiError> {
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
    let default_ip_focus = state.ip_focus_default;
    let engine = state.engine();
    let text = params.text;

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let resolved = resolve_effective_focus(
            &engine,
            opts.focus_point,
            focus_ip.as_deref(),
            default_ip_focus,
            &headers,
            peer,
        );
        opts.focus_point = resolved.point;
        let resp = engine.query(&text, &opts)?;
        Ok((format_search_output(&resp, &fmt), resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "query_failed", e.to_string(), "Check query syntax and index health"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn v1_search_structured_get(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<StructuredParams>,
) -> Result<Response, ApiError> {
    execute_structured_http(state, peer, headers, params).await
}

async fn v1_search_structured_post(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(params): Json<StructuredParams>,
) -> Result<Response, ApiError> {
    execute_structured_http(state, peer, headers, params).await
}

async fn execute_structured_http(
    state: AppState,
    peer: SocketAddr,
    headers: HeaderMap,
    params: StructuredParams,
) -> Result<Response, ApiError> {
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
    let explicit_focus = params.focus_lat.zip(params.focus_lon);
    let focus_ip = params.focus_ip;
    let default_ip_focus = state.ip_focus_default;
    let mut req = StructuredQuery {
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
        focus_point: explicit_focus,
        boundary_rect,
        explain: params.explain,
    };
    let fmt = params.format.unwrap_or_else(|| "pelias".to_string());
    let engine = state.engine();

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let resolved = resolve_effective_focus(
            &engine,
            req.focus_point,
            focus_ip.as_deref(),
            default_ip_focus,
            &headers,
            peer,
        );
        req.focus_point = resolved.point;
        let resp = engine.structured(&req)?;
        let out = match fmt.to_ascii_lowercase().as_str() {
            "compact" => to_compact_structured_json(&resp),
            "raw" => serde_json::to_value(&resp)?,
            _ => to_pelias_structured_geojson(&resp),
        };
        Ok((out, resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "structured_failed", e.to_string(), "Provide at least one structured address field"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn v1_verify_get(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<VerifyParams>,
) -> Result<Response, ApiError> {
    execute_verify_http(state, peer, headers, params).await
}

async fn v1_verify_post(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(params): Json<VerifyParams>,
) -> Result<Response, ApiError> {
    execute_verify_http(state, peer, headers, params).await
}

async fn execute_verify_http(
    state: AppState,
    peer: SocketAddr,
    headers: HeaderMap,
    params: VerifyParams,
) -> Result<Response, ApiError> {
    let profile = match params.profile.as_deref() {
        None => RankingProfile::Delivery,
        Some(s) => parse_profile_param(Some(s))?,
    };
    let explicit_focus = params.focus_lat.zip(params.focus_lon);
    let focus_ip = params.focus_ip;
    let default_ip_focus = state.ip_focus_default;
    let engine = state.engine();

    let has_structured = params.address.is_some()
        || params.housenumber.is_some()
        || params.street.is_some()
        || params.locality.is_some()
        || params.postalcode.is_some()
        || params.apn.is_some();
    let freeform_text = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if freeform_text.is_none() && !has_structured {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "empty_verify_request",
            "pass 'text' or at least one structured address field (street, housenumber, locality, postalcode, apn)",
            "Example: GET /v1/verify?text=1735+Market+St+Floor+52+Philadelphia+PA+19103",
        ));
    }

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let resolved = resolve_effective_focus(
            &engine,
            explicit_focus,
            focus_ip.as_deref(),
            default_ip_focus,
            &headers,
            peer,
        );
        if let Some(text) = freeform_text {
            let opts = QueryOptions {
                limit: 5,
                focus_point: resolved.point,
                profile,
                ..QueryOptions::default()
            };
            let resp = engine.query(&text, &opts)?;
            Ok((to_verify_json(&resp, &[]), resolved))
        } else {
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
                limit: 5,
                focus_point: resolved.point,
                boundary_rect: None,
                explain: false,
            };
            let resp = engine.structured(&req)?;
            let sr = SearchResponse {
                query: resp.canonical_query,
                results: resp.results,
                timings: resp.timings,
                explain: resp.explain,
            };
            Ok((to_verify_json(&sr, &resp.field_conflicts), resolved))
        }
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "verify_failed", e.to_string(), "Check address parameters"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn v1_autocomplete(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<SearchParams>,
) -> Result<Response, ApiError> {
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
    let default_ip_focus = state.ip_focus_default;
    let engine = state.engine();
    let text = params.text;

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let resolved = resolve_effective_focus(
            &engine,
            opts.focus_point,
            focus_ip.as_deref(),
            default_ip_focus,
            &headers,
            peer,
        );
        opts.focus_point = resolved.point;
        let resp = engine.autocomplete(&text, &opts)?;
        Ok((format_autocomplete_output(&resp, &fmt), resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "autocomplete_failed", e.to_string(), "Check query parameters"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn v1_geoip(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<GeoIpParams>,
) -> Result<Json<Value>, ApiError> {
    if state.engine().geoip_metadata().is_none() {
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
    let engine = state.engine();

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
    if state.engine().geoip_metadata().is_none() {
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
    let engine = state.engine();
    let ips = req.ips;
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let outcomes = engine.geoip_batch(&ips)?;
        let results: Vec<Value> = ips
            .iter()
            .zip(outcomes)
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
    if state.engine().timezone_metadata().is_none() {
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
    let engine = state.engine();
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
    if state.engine().timezone_metadata().is_none() {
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
    let engine = state.engine();
    let body = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
        let t0 = Instant::now();
        let coords: Vec<(f64, f64, Option<i64>)> = points
            .iter()
            .map(|p| (p.lat, p.lon, p.timestamp.or(default_ts)))
            .collect();
        let outcomes = engine.timezone_batch(&coords)?;
        let results: Vec<Value> = points
            .iter()
            .zip(outcomes)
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
    let engine = state.engine();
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
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<NearbyParams>,
) -> Result<Response, ApiError> {
    execute_nearby_http(state, peer, headers, params).await
}

async fn v1_nearby_post(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(params): Json<NearbyParams>,
) -> Result<Response, ApiError> {
    execute_nearby_http(state, peer, headers, params).await
}

async fn execute_nearby_http(
    state: AppState,
    peer: SocketAddr,
    headers: HeaderMap,
    params: NearbyParams,
) -> Result<Response, ApiError> {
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
    let focus_ip = params.focus_ip;
    let default_ip_focus = state.ip_focus_default;
    let engine = state.engine();

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let resolved = if req.anchor_point.is_some() {
            // Explicit anchor coordinates already pinpoint the search center.
            ResolvedFocus {
                point: req.focus_point,
                source: if req.focus_point.is_some() {
                    FocusSource::ExplicitPoint
                } else {
                    FocusSource::None
                },
            }
        } else {
            resolve_effective_focus(
                &engine,
                req.focus_point,
                focus_ip.as_deref(),
                default_ip_focus,
                &headers,
                peer,
            )
        };
        req.focus_point = resolved.point;
        let resp = engine.nearby(&req)?;
        let out = match fmt.to_ascii_lowercase().as_str() {
            "compact" => to_compact_nearby_json(&resp),
            "raw" => serde_json::to_value(&resp)?,
            _ => to_pelias_nearby_geojson(&resp),
        };
        Ok((out, resolved))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "nearby_failed", e.to_string(), "Verify anchor location"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn v1_batch(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<BatchRequest>,
) -> Result<Response, ApiError> {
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
    let focus_ip = req.focus_ip;
    let default_ip_focus = state.ip_focus_default;
    let engine = state.engine();

    let items: Vec<_> = req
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

    let (body, resolved_focus) = tokio::task::spawn_blocking(move || -> anyhow::Result<(Value, ResolvedFocus)> {
        let t0 = Instant::now();
        let any_unfocused = items.iter().any(|(_, _, f)| f.is_none());
        let batch_focus = if any_unfocused {
            resolve_effective_focus(
                &engine,
                None,
                focus_ip.as_deref(),
                default_ip_focus,
                &headers,
                peer,
            )
        } else {
            ResolvedFocus {
                point: None,
                source: FocusSource::ExplicitPoint,
            }
        };
        let results: Vec<Value> = items
            .par_iter()
            .map(|(id, q, focus)| {
                let opts = QueryOptions {
                    limit,
                    focus_point: focus.or(batch_focus.point),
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
        let out = json!({
            "count": results.len(),
            "total_ms": (elapsed_ms * 100.0).round() / 100.0,
            "qps": qps.round(),
            "results": results,
        });
        Ok((out, batch_focus))
    })
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "join_error", e.to_string(), "Retry request"))?
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, "batch_failed", e.to_string(), "Check batch payload"))?;

    Ok(json_with_focus_headers(body, resolved_focus))
}

async fn llms_txt(State(state): State<AppState>) -> impl IntoResponse {
    let meta = state.engine().metadata();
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
         - Origin-IP proximity sorting is enabled by default when `geoip.db` is loaded (`ip_focus_default={}`); override per request with `focus.point.lat`/`focus.point.lon`, `focus.ip=<ip>`, or `focus.ip=off` (or start server with `--no-ip-focus` / `TEXSPACE_IP_FOCUS=false`).\n\
         - Machine-readable OpenAPI 3.1 schema: `GET /openapi.json`\n\
         - Live index inventory & bounding boxes: `GET /v1/meta`\n\
         - Native stdio MCP server for Claude / Cursor / Antigravity: `texspace mcp --db <path>`\n\
         \n\
         ## Endpoints\n\
         - `GET /v1/search?text=<query>&size=5&profile=balanced&format=compact` — Freeform geocoding (addresses, APNs/TMKs, intersections, POIs, typos, conflicting cities; defaults to origin-IP proximity sorting, override with `focus.ip=off|auto|<ip>` or `focus.point.lat`/`lon`)\n\
         - `GET|POST /v1/search/structured` — Field-level geocoding (`housenumber`, `street`, `unit`, `locality`, `region`, `postalcode`, `apn`, `address`, optional `focus.ip`) with `field_conflicts`\n\
         - `GET|POST /v1/verify` — Address verification, deliverability grading (`verified_parcel`, `verified_rooftop`, `verified_building`, `interpolated`, `po_box`, `street_only`, `unverified`), standardized postal `formatted_lines`, structured `components`, and machine-readable `corrections`\n\
         - `GET /v1/reverse?point.lat=<lat>&point.lon=<lon>&format=compact` — 4-tier reverse geocoding (Parcel PIP -> Address -> POI/Street -> WOF hierarchy)\n\
         - `GET /v1/autocomplete?text=<prefix>&format=compact` — Sub-2ms checkout-ready typeahead with UTF-8 `highlights` spans and structured `components` (defaults to origin-IP proximity sorting, override with `focus.point.lat`/`lon` or `focus.ip=off|auto|<ip>`)\n\
         - `GET|POST /v1/nearby?q=hospitals+within+2km+of+SFO&format=compact` — Relational proximity & directional search (`within 2km of`, `near`, `200m north of`, optional `focus.ip`)\n\
         - `POST /v1/batch` — Multi-threaded parallel bulk geocoding (up to 10,000 queries/request; optional top-level `focus_ip`: `\"auto\"`, `\"off\"`, or explicit IP)\n\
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
        state.ip_focus_default,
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
                        {"name": "focus.ip", "in": "query", "schema": {"type": "string"}, "description": "Origin-IP proximity override: 'auto' (caller IP, server default when geoip.db is loaded), 'off'/'none' (disable), or explicit IPv4/IPv6"},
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
                        {"name": "focus.point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.ip", "in": "query", "schema": {"type": "string"}, "description": "Origin-IP proximity override: 'auto', 'off'/'none', or explicit IPv4/IPv6"},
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
            "/v1/verify": {
                "get": {
                    "operationId": "verifyAddressGet",
                    "summary": "Verify, standardize, and grade address deliverability with structured components, postal lines, and correction flags",
                    "parameters": [
                        {"name": "text", "in": "query", "schema": {"type": "string"}},
                        {"name": "housenumber", "in": "query", "schema": {"type": "string"}},
                        {"name": "street", "in": "query", "schema": {"type": "string"}},
                        {"name": "unit", "in": "query", "schema": {"type": "string"}},
                        {"name": "locality", "in": "query", "schema": {"type": "string"}},
                        {"name": "region", "in": "query", "schema": {"type": "string"}},
                        {"name": "postalcode", "in": "query", "schema": {"type": "string"}},
                        {"name": "country", "in": "query", "schema": {"type": "string"}},
                        {"name": "focus.ip", "in": "query", "schema": {"type": "string"}}
                    ],
                    "responses": {"200": {"description": "Verification & standardization result"}}
                },
                "post": {
                    "operationId": "verifyAddressPost",
                    "summary": "Verify and standardize an address via JSON body",
                    "responses": {"200": {"description": "Verification & standardization result"}}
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
                        {"name": "focus.ip", "in": "query", "schema": {"type": "string"}, "description": "Origin-IP proximity override: 'auto' (caller IP, server default when geoip.db is loaded), 'off'/'none' (disable), or explicit IPv4/IPv6"},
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
                        {"name": "focus.point.lat", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.point.lon", "in": "query", "schema": {"type": "number"}},
                        {"name": "focus.ip", "in": "query", "schema": {"type": "string"}, "description": "Origin-IP proximity override for ambiguous anchor queries: 'auto', 'off'/'none', or explicit IPv4/IPv6"},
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

fn format_autocomplete_output(resp: &texspace_engine::SearchResponse, fmt: &str) -> Value {
    match fmt.to_ascii_lowercase().as_str() {
        "compact" => to_compact_autocomplete_json(resp),
        "raw" => serde_json::to_value(resp).unwrap_or_else(|_| to_compact_autocomplete_json(resp)),
        _ => to_pelias_autocomplete_geojson(resp),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn fake_lookup(ip: &str) -> Option<(f64, f64)> {
        match ip {
            "203.0.113.10" => Some((37.7749, -122.4194)), // San Francisco
            "198.51.100.20" => Some((40.7128, -74.0060)), // New York
            _ => None,
        }
    }

    #[test]
    fn origin_ip_focus_defaults_on_and_respects_all_overrides() {
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HeaderName::from_static("cf-connecting-ip"),
            HeaderValue::from_static("203.0.113.10"),
        );

        // 1. Default enabled + no params -> uses origin IP from CF-Connecting-IP
        let r = resolve_effective_focus_with_lookup(
            None,
            None,
            true,
            true,
            &headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r.point, Some((37.7749, -122.4194)));
        assert_eq!(r.source, FocusSource::OriginIp);
        assert_eq!(r.header_value(), "origin-ip");
        let resp = json_with_focus_headers(json!({}), r);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
        assert_eq!(resp.headers().get("x-texspace-focus").unwrap(), "origin-ip");

        // 2. Per-request opt-out (`focus.ip=off` / `none` / `false`) -> disables origin IP & stays cacheable
        for off in ["off", "none", "false", "0"] {
            let r = resolve_effective_focus_with_lookup(
                None,
                Some(off),
                true,
                true,
                &headers,
                peer,
                fake_lookup,
            );
            assert_eq!(r.point, None);
            assert_eq!(r.source, FocusSource::None);
            let resp = json_with_focus_headers(json!({}), r);
            assert!(resp.headers().get(header::CACHE_CONTROL).is_none());
            assert_eq!(resp.headers().get("x-texspace-focus").unwrap(), "none");
        }

        // 3. Explicit focus.point ALWAYS overrides origin IP and stays cacheable
        let r = resolve_effective_focus_with_lookup(
            Some((48.8566, 2.3522)),
            None,
            true,
            true,
            &headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r.point, Some((48.8566, 2.3522)));
        assert_eq!(r.source, FocusSource::ExplicitPoint);
        let resp = json_with_focus_headers(json!({}), r);
        assert!(resp.headers().get(header::CACHE_CONTROL).is_none());
        assert_eq!(resp.headers().get("x-texspace-focus").unwrap(), "point");

        // 4. Explicit focus.ip=<ip> overrides origin IP and stays cacheable
        let r = resolve_effective_focus_with_lookup(
            None,
            Some("198.51.100.20"),
            true,
            true,
            &headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r.point, Some((40.7128, -74.0060)));
        assert_eq!(r.source, FocusSource::ExplicitIp);
        let resp = json_with_focus_headers(json!({}), r);
        assert!(resp.headers().get(header::CACHE_CONTROL).is_none());
        assert_eq!(resp.headers().get("x-texspace-focus").unwrap(), "ip");

        // 5. Server-wide opt-out (`ip_focus_default = false`) disables default, allows per-request `focus.ip=auto`
        let r_off = resolve_effective_focus_with_lookup(
            None,
            None,
            false,
            true,
            &headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r_off.point, None);
        assert_eq!(r_off.source, FocusSource::None);

        let r_auto = resolve_effective_focus_with_lookup(
            None,
            Some("auto"),
            false,
            true,
            &headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r_auto.point, Some((37.7749, -122.4194)));
        assert_eq!(r_auto.source, FocusSource::OriginIp);

        // 6. Unmapped/loopback origin IP still sets private, no-store so cache is never poisoned
        let empty_headers = HeaderMap::new();
        let r_loopback = resolve_effective_focus_with_lookup(
            None,
            None,
            true,
            true,
            &empty_headers,
            peer,
            fake_lookup,
        );
        assert_eq!(r_loopback.point, None);
        assert_eq!(r_loopback.source, FocusSource::OriginIp);
        assert_eq!(r_loopback.header_value(), "origin-ip-unresolved");
        let resp = json_with_focus_headers(json!({}), r_loopback);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, no-store"
        );
    }

    #[test]
    fn engine_slot_hot_reloads_atomically_without_dropping_active_handles() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_hot_reload_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");

        // Build minimal v1 index with one city
        let b1 = texspace_index::IndexBuilder::new(texspace_index::BuildConfig::default());
        b1.build(
            &db,
            vec![texspace_ingest::RawEntity {
                source: texspace_ingest::Source::Wof,
                layer: texspace_ingest::Layer::Locality,
                source_id: "city:1".into(),
                name: "AlphaCity".into(),
                shortcode: String::new(),
                attributes: vec!["alphacity".into()],
                lat: 37.77,
                lon: -122.42,
                popularity: 0.8,
                parents: vec![],
                geometry: geo::Geometry::Point(geo::Point::new(-122.42, 37.77)),
                point_radius_m: 2000.0,
            }],
            vec![],
            vec![],
        )
        .unwrap();

        let slot = EngineSlot::open(db.clone(), vec![], None, None).unwrap();
        assert_eq!(slot.reloads(), 0);
        let old_handle = slot.engine();
        let r1 = old_handle
            .query("AlphaCity", &QueryOptions::default())
            .unwrap();
        assert_eq!(r1.results.len(), 1);

        // Atomically replace DB on disk with v2 index containing BetaCity
        let tmp_db = dir.join("test.db.new");
        let b2 = texspace_index::IndexBuilder::new(texspace_index::BuildConfig::default());
        b2.build(
            &tmp_db,
            vec![texspace_ingest::RawEntity {
                source: texspace_ingest::Source::Wof,
                layer: texspace_ingest::Layer::Locality,
                source_id: "city:2".into(),
                name: "BetaCity".into(),
                shortcode: String::new(),
                attributes: vec!["betacity".into()],
                lat: 40.71,
                lon: -74.00,
                popularity: 0.8,
                parents: vec![],
                geometry: geo::Geometry::Point(geo::Point::new(-74.00, 40.71)),
                point_radius_m: 2000.0,
            }],
            vec![],
            vec![],
        )
        .unwrap();
        std::fs::rename(&tmp_db, &db).unwrap();

        let reloads = slot.reload("test").unwrap();
        assert_eq!(reloads, 1);
        let new_handle = slot.engine();
        let r2 = new_handle
            .query("BetaCity", &QueryOptions::default())
            .unwrap();
        assert_eq!(r2.results.len(), 1);
        assert_eq!(r2.results[0].name, "BetaCity");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn txg_http_handlers_return_pelias_geojson_and_compact() {
        let dir = std::env::temp_dir().join(format!(
            "texspace_txg_serve_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sf.db");
        let shard = dir.join("sf.txg");
        texspace_index::IndexBuilder::new(texspace_index::BuildConfig::default())
            .build(
                &db,
                vec![texspace_ingest::RawEntity {
                    source: texspace_ingest::Source::Geonames,
                    layer: texspace_ingest::Layer::Landmark,
                    source_id: "gn:5352844".into(),
                    name: "Golden Gate Bridge".into(),
                    shortcode: String::new(),
                    attributes: vec![texspace_text::normalize_attribute("Golden Gate Bridge")],
                    lat: 37.8199,
                    lon: -122.4783,
                    popularity: 0.96,
                    parents: vec![],
                    geometry: geo::Geometry::Point(geo::Point::new(-122.4783, 37.8199)),
                    point_radius_m: 500.0,
                }],
                vec![],
                vec![],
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

        let engine = texspace_txg::TxgLocalEngine::open(&shard).unwrap();
        let (shard_count, format_version) = engine.warm_router().unwrap();
        let geoip_db = dir.join("geoip.db");
        texspace_index::GeoIpBuilder::build_from_records(
            &geoip_db,
            &[texspace_index::GeoIpBlockInput {
                start_ip: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 0)),
                end_ip: IpAddr::V4(Ipv4Addr::new(8, 8, 8, 255)),
                country_code: "US".into(),
                region: "California".into(),
                city: "Mountain View".into(),
                postcode: "94043".into(),
                lat: 37.3861,
                lon: -122.0839,
                accuracy_km: 10,
                timezone: "America/Los_Angeles".into(),
            }],
            &[],
            "test",
        )
        .unwrap();
        let geoip_reader = texspace_index::GeoIpReader::open(&geoip_db).unwrap();
        let geoip_meta = geoip_reader.metadata();
        let st = TxgServerState {
            engine: Arc::new(engine),
            geoip: Some(Arc::new(Mutex::new(geoip_reader))),
            geoip_meta: Some(geoip_meta),
            shard_count,
            format_version,
            max_batch_size: 100,
            batch_sem: Arc::new(Semaphore::new(4)),
            cache_seconds: 300,
            ip_focus_default: true,
        };
        let _router = build_txg_router(st.clone());
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 12345);

        let Json(health) = txg_health(State(st.clone())).await;
        assert_eq!(health["status"], "ok");
        assert_eq!(health["backend"], "txg_mmap");
        assert_eq!(health["txg_version"], 4);
        assert_eq!(health["geoip_loaded"], true);
        assert_eq!(health["ip_focus_active"], true);
        assert!(health["version"].as_str().is_some_and(|v| !v.is_empty()));

        // Default /v1/search must return Pelias GeoJSON FeatureCollection
        let resp = txg_v1_search(
            State(st.clone()),
            ConnectInfo(peer),
            HeaderMap::new(),
            Query(SearchParams {
                text: "Golden Gate Bridge".into(),
                size: 3,
                focus_lat: None,
                focus_lon: None,
                focus_ip: Some("off".into()),
                min_lat: None,
                min_lon: None,
                max_lat: None,
                max_lon: None,
                profile: None,
                format: None,
                explain: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp.headers().get("x-texspace-focus").unwrap(), "none");
        let pelias_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let pelias: Value = serde_json::from_slice(&pelias_bytes).unwrap();
        assert_eq!(pelias["type"], "FeatureCollection");
        assert_eq!(pelias["features"][0]["properties"]["label"], "Golden Gate Bridge");

        // ?format=compact returns compact TXG response with latency ms
        let resp_c = txg_v1_search(
            State(st.clone()),
            ConnectInfo(peer),
            HeaderMap::new(),
            Query(SearchParams {
                text: "Golden Gate Bridge".into(),
                size: 3,
                focus_lat: None,
                focus_lon: None,
                focus_ip: Some("8.8.8.8".into()),
                min_lat: None,
                min_lon: None,
                max_lat: None,
                max_lon: None,
                profile: None,
                format: Some("compact".into()),
                explain: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(resp_c.headers().get("x-texspace-focus").unwrap(), "ip");
        let compact_bytes = axum::body::to_bytes(resp_c.into_body(), usize::MAX).await.unwrap();
        let compact: Value = serde_json::from_slice(&compact_bytes).unwrap();
        assert_eq!(compact["results"][0]["label"], "Golden Gate Bridge");
        assert!(compact["ms"].is_number());

        // /v1/verify returns coordinates object alongside lat/lon and ms
        let resp_v = txg_v1_verify_get(
            State(st.clone()),
            ConnectInfo(peer),
            HeaderMap::new(),
            Query(VerifyParams {
                text: Some("Golden Gate Bridge".into()),
                address: None,
                housenumber: None,
                street: None,
                unit: None,
                neighbourhood: None,
                locality: None,
                county: None,
                region: None,
                postalcode: None,
                country: None,
                apn: None,
                focus_lat: None,
                focus_lon: None,
                focus_ip: Some("off".into()),
                profile: None,
            }),
        )
        .await
        .unwrap();
        let verify_bytes = axum::body::to_bytes(resp_v.into_body(), usize::MAX).await.unwrap();
        let verify_val: Value = serde_json::from_slice(&verify_bytes).unwrap();
        assert!(verify_val["coordinates"]["lat"].is_number());
        assert!(verify_val["ms"].is_number());

        // /v1/geoip returns Mountain View for 8.8.8.8
        let Json(geo) = txg_v1_geoip(
            State(st.clone()),
            ConnectInfo(peer),
            HeaderMap::new(),
            Query(GeoIpParams {
                ip: Some("8.8.8.8".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(geo["found"], true);
        assert_eq!(geo["city"], "Mountain View");
        assert_eq!(geo["timezone"], "America/Los_Angeles");

        // /v1/geoip/batch returns batch with total_ms + qps
        let Json(geo_batch) = txg_v1_geoip_batch(
            State(st.clone()),
            Json(GeoIpBatchRequest {
                ips: vec!["8.8.8.8".into()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(geo_batch["count"], 1);
        assert_eq!(geo_batch["results"][0]["city"], "Mountain View");
        assert!(geo_batch["total_ms"].is_number());

        // /v1/reverse returns Pelias GeoJSON FeatureCollection by default
        let Json(rev) = txg_v1_reverse(
            State(st.clone()),
            Query(ReverseParams {
                lat: 37.8199,
                lon: -122.4783,
                size: 3,
                radius_km: None,
                format: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(rev["type"], "FeatureCollection");
        assert_eq!(rev["features"][0]["properties"]["name"], "Golden Gate Bridge");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
