use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use texspace_engine::{
    to_pelias_geojson, to_pelias_reverse_geojson, QueryOptions, ReverseOptions, TexspaceEngine,
};
use tracing::info;

#[derive(Clone)]
struct AppState {
    db_path: Arc<PathBuf>,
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
    #[serde(rename = "boundary.rect.min_lat")]
    min_lat: Option<f64>,
    #[serde(rename = "boundary.rect.min_lon")]
    min_lon: Option<f64>,
    #[serde(rename = "boundary.rect.max_lat")]
    max_lat: Option<f64>,
    #[serde(rename = "boundary.rect.max_lon")]
    max_lon: Option<f64>,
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
}

fn default_size() -> usize {
    10
}

pub async fn run_server(db_path: PathBuf, host: &str, port: u16) -> Result<()> {
    // Verify DB or partitioned router opens cleanly at startup.
    let _ = TexspaceEngine::open(&db_path)?;

    let state = AppState {
        db_path: Arc::new(db_path),
    };

    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/search", get(v1_search))
        .route("/v1/autocomplete", get(v1_autocomplete))
        .route("/v1/reverse", get(v1_reverse))
        .with_state(state);

    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!(%addr, "listening for Pelias-compatible /v1/search, /v1/autocomplete, /v1/reverse requests");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "engine": "texspace3",
        "endpoints": ["/v1/search", "/v1/autocomplete", "/v1/reverse"]
    }))
}

async fn v1_search(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let opts = search_params_to_opts(&params);
    let db_path = state.db_path.clone();
    let text = params.text;

    let geojson = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let engine = TexspaceEngine::open(&db_path)?;
        let resp = engine.query(&text, &opts)?;
        Ok(to_pelias_geojson(&resp))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(geojson))
}

async fn v1_autocomplete(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let opts = search_params_to_opts(&params);
    let db_path = state.db_path.clone();
    let text = params.text;

    let geojson = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let engine = TexspaceEngine::open(&db_path)?;
        let resp = engine.autocomplete(&text, &opts)?;
        Ok(to_pelias_geojson(&resp))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(geojson))
}

async fn v1_reverse(
    State(state): State<AppState>,
    Query(params): Query<ReverseParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let opts = ReverseOptions {
        limit: params.size.clamp(1, 50),
        max_radius_m: params.radius_km.unwrap_or(2.5).clamp(0.05, 50.0) * 1000.0,
    };
    let db_path = state.db_path.clone();
    let lat = params.lat;
    let lon = params.lon;

    let geojson = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        let engine = TexspaceEngine::open(&db_path)?;
        let resp = engine.reverse(lat, lon, &opts)?;
        Ok(to_pelias_reverse_geojson(&resp))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(geojson))
}

fn search_params_to_opts(params: &SearchParams) -> QueryOptions {
    let boundary_rect = match (
        params.min_lat,
        params.min_lon,
        params.max_lat,
        params.max_lon,
    ) {
        (Some(a), Some(b), Some(c), Some(d)) => Some((a, b, c, d)),
        _ => None,
    };
    QueryOptions {
        limit: params.size.clamp(1, 50),
        focus_point: params.focus_lat.zip(params.focus_lon),
        boundary_rect,
        ..QueryOptions::default()
    }
}
