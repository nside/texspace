//! Top-level [`TexspaceEngine`] facade supporting single-shard, multi-pack, and partitioned planet routing.

mod merge;
mod partitioned;
mod pool;
mod shard_select;

pub(crate) use pool::{
    with_cached_geoip, with_cached_reader, with_cached_reader_budget, with_cached_router,
    with_cached_timezone,
};

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use texspace_index::{
    GeoIpMetadata, GeoIpResult, IndexReader, OsmDeltaMetadata, OsmDeltaStore, RouterReader,
    ShardDescriptor, TimezoneMetadata, TimezoneResult,
};
use texspace_ingest::{Layer, Source};
use texspace_spatial::parse_direct_location;

use crate::{
    execute_autocomplete, execute_query, execute_reverse, QueryOptions, QueryTimingsMs,
    ReverseOptions, ReverseResponse, SearchResponse, SearchResult,
};
use merge::{merge_and_dedupe_autocomplete, merge_and_dedupe_results};
use partitioned::{
    execute_multipack_autocomplete, execute_multipack_query, execute_partitioned_autocomplete,
    execute_partitioned_query, execute_partitioned_reverse,
};
use pool::file_fingerprint;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayDescriptor {
    pub name: String,
    pub path: PathBuf,
    pub entities: i64,
    pub attributes: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineMetadata {
    pub engine: String,
    pub version: String,
    pub mode: String,
    pub router_schema_version: Option<String>,
    pub total_entities: i64,
    pub total_attributes: i64,
    pub total_parcels: i64,
    pub shards: Vec<ShardDescriptor>,
    pub overlays: Vec<OverlayDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geoip: Option<GeoIpMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<TimezoneMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub osm_delta: Option<OsmDeltaMetadata>,
    pub ranking_profiles: Vec<String>,
}

#[derive(Clone, Debug)]
enum EngineInner {
    Single {
        core_path: PathBuf,
        parcels_path: Option<PathBuf>,
        name: String,
        meta_entities: i64,
        meta_attributes: i64,
        meta_parcels: i64,
        bbox: (f64, f64, f64, f64),
    },
    Partitioned {
        router_path: PathBuf,
        router_schema_version: Option<String>,
        shards: Vec<ShardDescriptor>,
    },
    /// Router-less multi-pack mode for mobile & edge apps (`world_base.db` + 0..N downloaded metro packs).
    MultiPack {
        shards: Vec<ShardDescriptor>,
    },
}

/// Unified, `Clone + Send + Sync` query handle backed by a persistent thread-local SQLite
/// reader pool + hot in-memory attribute/trigram/WOF caches.
///
/// Transparently operates on:
///   - a single SQLite index (`core.db` + optional sibling `parcels.db` & `buildings.db`), OR
///   - a horizontally partitioned directory (`router.db` v1/v2 + `shards/*/core.db`),
///   - plus zero or more pluggable private overlay shards (`--overlay custom.db`).
#[derive(Clone, Debug)]
pub struct TexspaceEngine {
    inner: EngineInner,
    overlays: Vec<OverlayDescriptor>,
    geoip: Option<GeoIpMetadata>,
    timezone: Option<TimezoneMetadata>,
    delta_path: Option<PathBuf>,
}

impl TexspaceEngine {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_overlays(path, &[])
    }

    /// Open 1..N standalone SQLite packs (e.g. `world_base.db` + downloaded mobile metro packs)
    /// without requiring a `router.db`. Ideal for iOS / Android apps where users dynamically
    /// add or remove offline regional packs.
    pub fn open_packs(pack_paths: &[PathBuf]) -> Result<Self> {
        Self::open_packs_with_overlays(pack_paths, &[])
    }

    pub fn open_packs_with_overlays(
        pack_paths: &[PathBuf],
        overlay_paths: &[PathBuf],
    ) -> Result<Self> {
        if pack_paths.is_empty() {
            anyhow::bail!("open_packs requires at least one SQLite pack path");
        }
        if pack_paths.len() == 1 {
            return Self::open_with_overlays(&pack_paths[0], overlay_paths);
        }
        let mut shards = Vec::with_capacity(pack_paths.len());
        for (idx, p) in pack_paths.iter().enumerate() {
            let core_abs = std::fs::canonicalize(p)
                .with_context(|| format!("resolving mobile pack {}", p.display()))?;
            let (name, ents, attrs, parcs, bbox) =
                with_cached_reader_budget(&core_abs, None, true, |reader| {
                    let meta = reader.read_meta().unwrap_or_default();
                    let name = meta
                        .get("pack_id")
                        .cloned()
                        .unwrap_or_else(|| {
                            core_abs
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("pack")
                                .to_string()
                        });
                    let ents = meta
                        .get("entities")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let attrs = meta
                        .get("attributes")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let parcs = meta
                        .get("parcels")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let min_la = meta
                        .get("min_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-90.0);
                    let min_lo = meta
                        .get("min_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-180.0);
                    let max_la = meta
                        .get("max_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(90.0);
                    let max_lo = meta
                        .get("max_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(180.0);
                    Ok((name, ents, attrs, parcs, (min_la, min_lo, max_la, max_lo)))
                })?;
            shards.push(ShardDescriptor {
                shard_id: idx as u32,
                name,
                core_path: core_abs,
                parcels_path: None,
                min_lat: bbox.0,
                min_lon: bbox.1,
                max_lat: bbox.2,
                max_lon: bbox.3,
                entities: ents,
                attributes: attrs,
                parcels: parcs,
            });
        }
        let auto_geoip = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("geoip.db"))
            .filter(|p| p.exists());
        let auto_tz = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("tz.db"))
            .filter(|p| p.exists());
        let auto_delta = pack_paths
            .first()
            .and_then(|p| p.parent())
            .map(|d| d.join("osm_delta.db"));
        let mut engine = Self {
            inner: EngineInner::MultiPack { shards },
            overlays: Vec::new(),
            geoip: None,
            timezone: None,
            delta_path: auto_delta,
        };
        if let Some(gp) = auto_geoip {
            let _ = engine.attach_geoip(&gp);
        }
        if let Some(tp) = auto_tz {
            let _ = engine.attach_timezone(&tp);
        }
        for ov in overlay_paths {
            engine.attach_overlay(ov)?;
        }
        Ok(engine)
    }

    pub fn open_with_overlays(path: &Path, overlay_paths: &[PathBuf]) -> Result<Self> {
        if path.is_dir() && RouterReader::resolve_router_path(path).is_none() {
            // Auto-detect mobile pack directory containing loose `*.db` files (e.g. `world_base.db` + `sf_bay.db`).
            let mut pack_files: Vec<PathBuf> = std::fs::read_dir(path)
                .with_context(|| format!("reading pack directory {}", path.display()))?
                .filter_map(|e| e.ok().map(|de| de.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension().and_then(|s| s.to_str()) == Some("db")
                        && !matches!(
                            p.file_name().and_then(|s| s.to_str()),
                            Some("router.db" | "parcels.db" | "buildings.db" | "geoip.db" | "tz.db" | "osm_delta.db")
                        )
                })
                .collect();
            pack_files.sort();
            if !pack_files.is_empty() {
                return Self::open_packs_with_overlays(&pack_files, overlay_paths);
            }
        }

        let inner = if let Some(router_path) = RouterReader::resolve_router_path(path) {
            let router_abs =
                std::fs::canonicalize(&router_path).unwrap_or_else(|_| router_path.clone());
            let (shards, router_schema_version) = with_cached_router(&router_abs, |router| {
                let meta = router.read_meta().unwrap_or_default();
                Ok((
                    router.shards().to_vec(),
                    meta.get("schema_version").cloned(),
                ))
            })?;
            EngineInner::Partitioned {
                router_path: router_abs,
                router_schema_version,
                shards,
            }
        } else {
            let core_abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            let parcels_path = core_abs
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|&n| n == "core.db")
                .and_then(|_| core_abs.parent().map(|d| d.join("parcels.db")))
                .filter(|p| p.exists());
            let (meta_entities, meta_attributes, meta_parcels, bbox) =
                with_cached_reader(&core_abs, parcels_path.as_deref(), |reader| {
                    let meta = reader.read_meta().unwrap_or_default();
                    let ents = meta
                        .get("entities")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let attrs = meta
                        .get("attributes")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let parcs = meta
                        .get("parcels")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0);
                    let min_la = meta
                        .get("min_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-90.0);
                    let min_lo = meta
                        .get("min_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(-180.0);
                    let max_la = meta
                        .get("max_lat")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(90.0);
                    let max_lo = meta
                        .get("max_lon")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(180.0);
                    Ok((ents, attrs, parcs, (min_la, min_lo, max_la, max_lo)))
                })?;
            let name = core_abs
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("single")
                .to_string();
            EngineInner::Single {
                core_path: core_abs,
                parcels_path,
                name,
                meta_entities,
                meta_attributes,
                meta_parcels,
                bbox,
            }
        };

        // Auto-discover sibling `geoip.db` and `osm_delta.db` next to `router.db` or `core.db`.
        // Note: `delta_path` is watched dynamically so `osm_delta.db` created or swapped at
        // runtime by `texspace sync-osm` / `apply-osc` hot-reloads with zero server restart!
        let base_dir = if path.is_dir() {
            Some(path.to_path_buf())
        } else {
            path.parent().map(Path::to_path_buf)
        };
        let auto_geoip = base_dir
            .as_ref()
            .map(|d| d.join("geoip.db"))
            .filter(|p| p.exists());
        let auto_tz = base_dir
            .as_ref()
            .map(|d| d.join("tz.db"))
            .filter(|p| p.exists());
        let auto_delta = base_dir.map(|d| d.join("osm_delta.db"));

        let mut engine = Self {
            inner,
            overlays: Vec::new(),
            geoip: None,
            timezone: None,
            delta_path: auto_delta,
        };
        if let Some(gp) = auto_geoip {
            let _ = engine.attach_geoip(&gp);
        }
        if let Some(tp) = auto_tz {
            let _ = engine.attach_timezone(&tp);
        }
        for ov in overlay_paths {
            engine.attach_overlay(ov)?;
        }
        Ok(engine)
    }

    /// Attach (or replace) an offline SQLite `tz.db` database for sub-millisecond IANA timezone
    /// lookups and automatic GeoIP timezone enrichment.
    pub fn attach_timezone(&mut self, tz_path: &Path) -> Result<()> {
        let tp_abs = std::fs::canonicalize(tz_path)
            .with_context(|| format!("resolving timezone database {}", tz_path.display()))?;
        let meta = with_cached_timezone(&tp_abs, |reader| Ok(reader.metadata()))?;
        self.timezone = Some(meta);
        Ok(())
    }

    pub fn timezone_metadata(&self) -> Option<&TimezoneMetadata> {
        self.timezone.as_ref()
    }

    /// Resolve `(lat, lon)` offline to its IANA timezone, UTC/DST offsets, and local time.
    pub fn timezone(
        &self,
        lat: f64,
        lon: f64,
        timestamp_opt: Option<i64>,
    ) -> Result<TimezoneResult> {
        let Some(meta) = &self.timezone else {
            anyhow::bail!(
                "no timezone database loaded (place tz.db alongside router.db/core.db or pass --tz)"
            );
        };
        with_cached_timezone(&meta.path, |reader| reader.lookup(lat, lon, timestamp_opt))
    }

    /// Resolve a batch of `(lat, lon, timestamp_opt)` points in parallel using `tz.db`.
    pub fn timezone_batch(
        &self,
        points: &[(f64, f64, Option<i64>)],
    ) -> Result<Vec<Result<TimezoneResult, String>>> {
        if self.timezone.is_none() {
            anyhow::bail!(
                "no timezone database loaded (place tz.db alongside router.db/core.db or pass --tz)"
            );
        }
        Ok(points
            .par_iter()
            .map(|&(lat, lon, ts)| self.timezone(lat, lon, ts).map_err(|e| e.to_string()))
            .collect())
    }

    /// Explicitly point this engine at an `osm_delta.db` live OSM replication file.
    pub fn attach_osm_delta(&mut self, delta_path: &Path) {
        self.delta_path = Some(delta_path.to_path_buf());
    }

    /// Path where this engine expects/watches its live `osm_delta.db` replication file.
    pub fn osm_delta_path(&self) -> Option<&Path> {
        self.delta_path.as_deref()
    }

    /// Live metadata of the active `osm_delta.db` (if present on disk).
    pub fn osm_delta_metadata(&self) -> Option<OsmDeltaMetadata> {
        let p = self.delta_path.as_deref()?;
        if file_fingerprint(p).len == 0 {
            return None;
        }
        OsmDeltaStore::read_metadata(p).ok()
    }

    fn active_delta_path(&self) -> Option<&Path> {
        let p = self.delta_path.as_deref()?;
        (file_fingerprint(p).len > 0).then_some(p)
    }

    /// Attach (or replace) an offline SQLite `geoip.db` database for sub-millisecond IPv4/IPv6
    /// geolocation, ASN lookup, and automatic `focus.ip` search biasing.
    pub fn attach_geoip(&mut self, geoip_path: &Path) -> Result<()> {
        let gp_abs = std::fs::canonicalize(geoip_path)
            .with_context(|| format!("resolving GeoIP database {}", geoip_path.display()))?;
        let meta = with_cached_geoip(&gp_abs, |reader| Ok(reader.metadata()))?;
        self.geoip = Some(meta);
        Ok(())
    }

    pub fn geoip_metadata(&self) -> Option<&GeoIpMetadata> {
        self.geoip.as_ref()
    }

    /// Resolve a single IPv4 or IPv6 address offline using the attached `geoip.db`.
    pub fn geoip(&self, ip: &str) -> Result<GeoIpResult> {
        let Some(meta) = &self.geoip else {
            anyhow::bail!(
                "no GeoIP database loaded (place geoip.db alongside router.db/core.db or pass --geoip)"
            );
        };
        let mut res = with_cached_geoip(&meta.path, |reader| reader.lookup(ip))?;
        // If a public IP block has coordinates without a city/region name, enrich via reverse PIP.
        if res.found && !res.is_private && res.city.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(rev) = self.reverse(
                    lat,
                    lon,
                    &ReverseOptions {
                        limit: 1,
                        max_radius_m: 15_000.0,
                    },
                ) {
                    if let Some(first) = rev.results.first() {
                        if res.city.is_none() {
                            res.city = first
                                .hierarchy
                                .locality
                                .clone()
                                .or_else(|| first.hierarchy.macrohood.clone());
                        }
                        if res.region.is_none() {
                            res.region = first.hierarchy.region.clone();
                        }
                        if res.postcode.is_none() {
                            res.postcode = first.hierarchy.postalcode.clone();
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
        // Automatically enrich missing GeoIP timezone (e.g. DB-IP City Lite) via offline `tz.db`.
        if res.found && !res.is_private && res.timezone.is_none() {
            if let (Some(lat), Some(lon)) = (res.lat, res.lon) {
                if let Ok(tz) = self.timezone(lat, lon, None) {
                    res.timezone = Some(tz.tzid);
                }
            }
        }
        Ok(res)
    }

    /// Resolve a batch of IPv4/IPv6 addresses in parallel using the attached `geoip.db`.
    pub fn geoip_batch(&self, ips: &[String]) -> Result<Vec<Result<GeoIpResult, String>>> {
        if self.geoip.is_none() {
            anyhow::bail!(
                "no GeoIP database loaded (place geoip.db alongside router.db/core.db or pass --geoip)"
            );
        }
        Ok(ips
            .par_iter()
            .map(|ip| self.geoip(ip).map_err(|e| e.to_string()))
            .collect())
    }

    /// Dynamically mount a private overlay SQLite shard on top of the base index without rebuilding.
    pub fn attach_overlay(&mut self, overlay_path: &Path) -> Result<()> {
        let ov_abs =
            std::fs::canonicalize(overlay_path).with_context(|| {
                format!("resolving overlay shard {}", overlay_path.display())
            })?;
        let (entities, attributes) = with_cached_reader(&ov_abs, None, |reader| {
            let meta = reader.read_meta().unwrap_or_default();
            let e = meta
                .get("entities")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let a = meta
                .get("attributes")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            Ok((e, a))
        })?;
        let name = ov_abs
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("overlay")
            .to_string();
        self.overlays.push(OverlayDescriptor {
            name,
            path: ov_abs,
            entities,
            attributes,
        });
        Ok(())
    }

    pub fn overlays(&self) -> &[OverlayDescriptor] {
        &self.overlays
    }

    pub fn shard_descriptors(&self) -> Option<&[ShardDescriptor]> {
        match &self.inner {
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                Some(shards)
            }
            EngineInner::Single { .. } => None,
        }
    }

    /// Return rich engine & shard metadata (used by `GET /v1/meta` and MCP `index_info`).
    pub fn metadata(&self) -> EngineMetadata {
        let (mode, router_schema_version, shards, total_entities, total_attributes, total_parcels) =
            match &self.inner {
                EngineInner::Single {
                    core_path,
                    parcels_path,
                    name,
                    meta_entities,
                    meta_attributes,
                    meta_parcels,
                    bbox,
                } => (
                    "single".to_string(),
                    None,
                    vec![ShardDescriptor {
                        shard_id: 0,
                        name: name.clone(),
                        core_path: core_path.clone(),
                        parcels_path: parcels_path.clone(),
                        min_lat: bbox.0,
                        min_lon: bbox.1,
                        max_lat: bbox.2,
                        max_lon: bbox.3,
                        entities: *meta_entities,
                        attributes: *meta_attributes,
                        parcels: *meta_parcels,
                    }],
                    *meta_entities,
                    *meta_attributes,
                    *meta_parcels,
                ),
                EngineInner::Partitioned {
                    router_schema_version,
                    shards,
                    ..
                } => {
                    let te: i64 = shards.iter().map(|s| s.entities).sum();
                    let ta: i64 = shards.iter().map(|s| s.attributes).sum();
                    let tp: i64 = shards.iter().map(|s| s.parcels).sum();
                    (
                        "partitioned".to_string(),
                        router_schema_version.clone(),
                        shards.clone(),
                        te,
                        ta,
                        tp,
                    )
                }
                EngineInner::MultiPack { shards } => {
                    let te: i64 = shards.iter().map(|s| s.entities).sum();
                    let ta: i64 = shards.iter().map(|s| s.attributes).sum();
                    let tp: i64 = shards.iter().map(|s| s.parcels).sum();
                    ("multi_pack".to_string(), None, shards.clone(), te, ta, tp)
                }
            };
        let ov_entities: i64 = self.overlays.iter().map(|o| o.entities).sum();
        let ov_attrs: i64 = self.overlays.iter().map(|o| o.attributes).sum();
        EngineMetadata {
            engine: "texspace".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            mode,
            router_schema_version,
            total_entities: total_entities + ov_entities,
            total_attributes: total_attributes + ov_attrs,
            total_parcels,
            shards,
            overlays: self.overlays.clone(),
            geoip: self.geoip.clone(),
            timezone: self.timezone.clone(),
            osm_delta: self.osm_delta_metadata(),
            ranking_profiles: vec![
                "balanced".to_string(),
                "delivery".to_string(),
                "real_estate".to_string(),
                "consumer".to_string(),
                "emergency".to_string(),
            ],
        }
    }

    pub fn query(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        // Fast-path direct coordinates, S2/H3 cells, Slippy tiles, quadkeys, geohashes, Plus Codes,
        // DMS/DDM, WKT, `geo:` URIs, and map URLs across all shards via direct reverse enrichment (`< 1 ms`).
        if let Some(loc) = parse_direct_location(text) {
            let t0 = Instant::now();
            let rev = self
                .reverse(
                    loc.lat,
                    loc.lon,
                    &ReverseOptions {
                        limit: 1,
                        max_radius_m: 500.0,
                    },
                )
                .ok();
            let top_rev = rev.and_then(|r| r.results.into_iter().next());
            let is_named_cell = matches!(
                loc.kind,
                "s2" | "h3" | "tile" | "quadkey" | "geohash" | "plus_code" | "wkt"
            );
            let (label, apn, parcel_geometry) = match top_rev {
                Some(r) if is_named_cell => (
                    format!("{} — {}", loc.label, r.label),
                    r.apn,
                    r.parcel_geometry,
                ),
                Some(r) => (
                    format!("{} ({:.5}, {:.5})", r.label, loc.lat, loc.lon),
                    r.apn,
                    r.parcel_geometry,
                ),
                None => (loc.label.clone(), None, None),
            };
            let direct_geom = loc
                .polygon
                .as_ref()
                .map(|ring| serde_json::json!({ "type": "Polygon", "coordinates": [ring] }));
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            return Ok(SearchResponse {
                query: text.to_string(),
                results: vec![SearchResult {
                    entity_id: 0,
                    source: Source::Osm,
                    layer: Layer::Address,
                    source_id: format!("{}:{:.6}:{:.6}", loc.kind, loc.lat, loc.lon),
                    name: text.trim().to_string(),
                    label,
                    lat: loc.lat,
                    lon: loc.lon,
                    score: 10.5,
                    confidence: 0.99,
                    match_type: loc.kind.to_string(),
                    match_level: loc.kind.to_string(),
                    housenumber: None,
                    unit: None,
                    apn,
                    parcel_geometry,
                    matched_attributes: vec![text.trim().to_string()],
                    matched_tokens: vec![text.trim().to_string()],
                    unmatched_tokens: Vec::new(),
                    conflicting_tokens: Vec::new(),
                    rank_features: None,
                    bbox: loc.bbox,
                    polygon: loc.polygon,
                    geometry: direct_geom,
                    zoom: loc.zoom,
                }],
                timings: QueryTimingsMs {
                    subsequence_ms: 0.0,
                    texspace_dfs_ms: 0.0,
                    resolve_rank_ms: ms,
                    total_ms: ms,
                },
                explain: None,
            });
        }

        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                name,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                let mut resp = execute_query(reader, text, opts)?;
                if let Some(exp) = &mut resp.explain {
                    exp.routed_shards = vec![name.clone()];
                }
                Ok(resp)
            })?,
            EngineInner::Partitioned {
                router_path,
                shards,
                ..
            } => execute_partitioned_query(router_path, shards, text, opts)?,
            EngineInner::MultiPack { shards } => execute_multipack_query(shards, text, opts)?,
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };

        // Suppress any deleted OSM source_ids from immutable base shards via indexed PK lookup.
        let mut merged = std::mem::take(&mut base.results);
        if let Some(dp) = active_delta {
            if let Ok((tombs, sr)) = with_cached_reader(dp, None, |reader| {
                let sids: Vec<&str> = merged.iter().map(|r| r.source_id.as_str()).collect();
                let tombs = reader.lookup_tombstones(&sids);
                let sr = execute_query(reader, text, opts)?;
                Ok((tombs, sr))
            }) {
                if !tombs.is_empty() {
                    merged.retain(|r| !tombs.contains(&r.source_id));
                }
                if let Some(exp) = &mut base.explain {
                    exp.routed_shards.push("osm_delta".to_string());
                    if let Some(dexp) = sr.explain {
                        exp.states_explored += dexp.states_explored;
                        exp.raw_interpretations += dexp.raw_interpretations;
                        exp.amrs.extend(dexp.amrs);
                    }
                }
                for mut hit in sr.results {
                    // Fresh live OSM diff tiebreak (+0.20) so modified/created records override
                    // older base-shard snapshots without beating stronger base matches.
                    hit.score += 0.20;
                    merged.push(hit);
                }
            }
        }

        if !self.overlays.is_empty() {
            let ov_responses: Vec<Result<(String, SearchResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_query(reader, text, opts)?))
                    })
                })
                .collect();

            for res in ov_responses {
                let (ov_name, sr) = res?;
                if let Some(exp) = &mut base.explain {
                    exp.routed_shards.push(format!("overlay:{ov_name}"));
                    if let Some(oexp) = sr.explain {
                        exp.states_explored += oexp.states_explored;
                        exp.raw_interpretations += oexp.raw_interpretations;
                        exp.amrs.extend(oexp.amrs);
                    }
                }
                for mut hit in sr.results {
                    // Slight tiebreak (+0.15) so caller's private overlay record overrides generic
                    // public duplicates at identical coordinates without distorting unrelated matches.
                    hit.score += 0.15;
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    merged.push(hit);
                }
            }
        }
        base.results = merge_and_dedupe_results(merged, limit);
        base.timings.total_ms += t_ov.elapsed().as_secs_f64() * 1000.0;
        Ok(base)
    }

    /// Sub-millisecond reverse geocoding (`(lat, lon)` -> Parcel PIP -> Address -> POI/Street -> WOF Hierarchy).
    pub fn reverse(&self, lat: f64, lon: f64, opts: &ReverseOptions) -> Result<ReverseResponse> {
        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                name,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                let mut resp = execute_reverse(reader, lat, lon, opts)?;
                resp.routed_shards = vec![name.clone()];
                Ok(resp)
            })?,
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                execute_partitioned_reverse(shards, lat, lon, opts)?
            }
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };

        if let Some(dp) = active_delta {
            if let Ok((tombs, resp)) = with_cached_reader(dp, None, |reader| {
                let sids: Vec<&str> = base.results.iter().map(|r| r.source_id.as_str()).collect();
                let tombs = reader.lookup_tombstones(&sids);
                let resp = execute_reverse(reader, lat, lon, opts)?;
                Ok((tombs, resp))
            }) {
                if !tombs.is_empty() {
                    base.results.retain(|r| !tombs.contains(&r.source_id));
                }
                base.routed_shards.push("osm_delta".to_string());
                base.results.extend(resp.results);
            }
        }

        if !self.overlays.is_empty() {
            let ov_res: Vec<Result<(String, ReverseResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_reverse(reader, lat, lon, opts)?))
                    })
                })
                .collect();

            for r in ov_res {
                let (ov_name, resp) = r?;
                base.routed_shards.push(format!("overlay:{ov_name}"));
                for mut hit in resp.results {
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    base.results.push(hit);
                }
            }
        }
        base.results.sort_unstable_by(|a, b| {
            a.distance_m
                .total_cmp(&b.distance_m)
                .then_with(|| b.confidence.total_cmp(&a.confidence))
        });
        base.results.truncate(limit);
        base.total_ms += t_ov.elapsed().as_secs_f64() * 1000.0;
        Ok(base)
    }

    /// Sub-3ms typeahead / autocomplete with S2 viewport & focus bias across partitioned shards & overlays.
    pub fn autocomplete(&self, text: &str, opts: &QueryOptions) -> Result<SearchResponse> {
        let mut base = match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                ..
            } => with_cached_reader(core_path, parcels_path.as_deref(), |reader| {
                execute_autocomplete(reader, text, opts)
            })?,
            EngineInner::Partitioned {
                router_path,
                shards,
                ..
            } => execute_partitioned_autocomplete(router_path, shards, text, opts)?,
            EngineInner::MultiPack { shards } => {
                execute_multipack_autocomplete(shards, text, opts)?
            }
        };

        let active_delta = self.active_delta_path();
        if self.overlays.is_empty() && active_delta.is_none() {
            return Ok(base);
        }

        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let mut merged = std::mem::take(&mut base.results);
        if let Some(dp) = active_delta {
            if let Ok((tombs, resp)) = with_cached_reader(dp, None, |reader| {
                let sids: Vec<&str> = merged.iter().map(|r| r.source_id.as_str()).collect();
                let tombs = reader.lookup_tombstones(&sids);
                let resp = execute_autocomplete(reader, text, opts)?;
                Ok((tombs, resp))
            }) {
                if !tombs.is_empty() {
                    merged.retain(|r| !tombs.contains(&r.source_id));
                }
                for mut hit in resp.results {
                    hit.score += 0.20;
                    merged.push(hit);
                }
            }
        }

        if !self.overlays.is_empty() {
            let ov_res: Vec<Result<(String, SearchResponse)>> = self
                .overlays
                .par_iter()
                .map(|ov| {
                    with_cached_reader(&ov.path, None, |reader| {
                        Ok((ov.name.clone(), execute_autocomplete(reader, text, opts)?))
                    })
                })
                .collect();

            for r in ov_res {
                let (ov_name, resp) = r?;
                for mut hit in resp.results {
                    hit.score += 0.15;
                    if !hit.source_id.starts_with("overlay:") {
                        hit.source_id = format!("overlay:{ov_name}:{}", hit.source_id);
                    }
                    merged.push(hit);
                }
            }
        }
        base.results = merge_and_dedupe_autocomplete(merged, limit);
        Ok(base)
    }

    /// Field-level structured geocoding with field-concordance scoring and messy-field recovery.
    pub fn structured(&self, req: &crate::StructuredQuery) -> Result<crate::StructuredResponse> {
        crate::execute_structured(self, req)
    }

    /// Relational spatial proximity & directional search (Paper Section 7).
    pub fn nearby(&self, req: &crate::NearbyQuery) -> Result<crate::NearbyResponse> {
        crate::execute_nearby(self, req)
    }

    /// Parse & execute a natural-language relational query such as `"hospitals within 2km of SFO"`
    /// or `"200m north of Market and Castro, San Francisco"`.
    pub fn nearby_text(&self, text: &str, limit: usize) -> Result<Option<crate::NearbyResponse>> {
        let Some(mut parsed) = crate::parse_relational_query(text) else {
            return Ok(None);
        };
        if limit > 0 {
            parsed.limit = limit;
        }
        Ok(Some(crate::execute_nearby(self, &parsed)?))
    }

    /// Visit each shard & overlay reader whose bounding box intersects the target `(min_lat, min_lon, max_lat, max_lon)`.
    /// Used by the relational spatial query engine (`nearby`).
    pub(crate) fn collect_from_bbox_readers<T: Send>(
        &self,
        min_lat: f64,
        min_lon: f64,
        max_lat: f64,
        max_lon: f64,
        f: impl Fn(&IndexReader, Option<&str>) -> Result<Vec<T>> + Sync,
    ) -> Result<Vec<T>> {
        let mut targets: Vec<(PathBuf, Option<PathBuf>, Option<String>)> = Vec::new();
        match &self.inner {
            EngineInner::Single {
                core_path,
                parcels_path,
                ..
            } => {
                targets.push((core_path.clone(), parcels_path.clone(), None));
            }
            EngineInner::Partitioned { shards, .. } | EngineInner::MultiPack { shards } => {
                for sd in shards {
                    if sd.max_lat >= min_lat - 0.1
                        && sd.min_lat <= max_lat + 0.1
                        && sd.max_lon >= min_lon - 0.1
                        && sd.min_lon <= max_lon + 0.1
                    {
                        targets.push((sd.core_path.clone(), sd.parcels_path.clone(), None));
                    }
                }
            }
        }
        for ov in &self.overlays {
            targets.push((ov.path.clone(), None, Some(ov.name.clone())));
        }

        let chunks: Vec<Result<Vec<T>>> = targets
            .par_iter()
            .map(|(core, parcels, ov_name)| {
                with_cached_reader(core, parcels.as_deref(), |reader| {
                    f(reader, ov_name.as_deref())
                })
            })
            .collect();

        let mut out = Vec::new();
        for c in chunks {
            out.extend(c?);
        }
        Ok(out)
    }
}

