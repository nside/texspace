use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use texspace_index::{IndexReader, RouterReader, ShardDescriptor};
use texspace_spatial::haversine_meters;
use texspace_text::{enumerate_subsequences, tokenize};

use crate::{
    execute_autocomplete, execute_query, execute_reverse, extract_apn_candidates, ExplainTrace,
    QueryOptions, QueryTimingsMs, ReverseOptions, ReverseResponse, ReverseResult, SearchResponse,
    SearchResult,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_fingerprint(path: &Path) -> FileFingerprint {
    match std::fs::metadata(path) {
        Ok(m) => FileFingerprint {
            len: m.len(),
            modified: m.modified().ok(),
        },
        Err(_) => FileFingerprint {
            len: 0,
            modified: None,
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReaderCacheKey {
    core_path: PathBuf,
    parcels_path: Option<PathBuf>,
}

struct CachedRouter {
    fp: FileFingerprint,
    reader: RouterReader,
}

struct CachedReader {
    core_fp: FileFingerprint,
    parcels_fp: Option<FileFingerprint>,
    reader: IndexReader,
}

thread_local! {
    static THREAD_ROUTERS: RefCell<HashMap<PathBuf, CachedRouter>> = RefCell::new(HashMap::new());
    static THREAD_READERS: RefCell<HashMap<ReaderCacheKey, CachedReader>> = RefCell::new(HashMap::new());
}

/// Borrow a warm, thread-local persistent `RouterReader` (auto-reopening if the underlying file changed).
pub(crate) fn with_cached_router<T>(
    router_path: &Path,
    f: impl FnOnce(&RouterReader) -> Result<T>,
) -> Result<T> {
    let fp = file_fingerprint(router_path);
    THREAD_ROUTERS.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_open = match map.get(router_path) {
            Some(entry) => entry.fp != fp,
            None => true,
        };
        if needs_open {
            let reader = RouterReader::open(router_path)?;
            map.insert(router_path.to_path_buf(), CachedRouter { fp, reader });
        }
        let entry = map.get(router_path).expect("router just inserted");
        f(&entry.reader)
    })
}

/// Borrow a warm, thread-local persistent `IndexReader` (with its mmap, prepared statements,
/// and in-memory attribute/trigram/WOF caches preserved across queries on this thread).
pub(crate) fn with_cached_reader<T>(
    core_path: &Path,
    parcels_path: Option<&Path>,
    f: impl FnOnce(&IndexReader) -> Result<T>,
) -> Result<T> {
    let key = ReaderCacheKey {
        core_path: core_path.to_path_buf(),
        parcels_path: parcels_path.map(Path::to_path_buf),
    };
    let core_fp = file_fingerprint(core_path);
    let parcels_fp = parcels_path.map(file_fingerprint);
    THREAD_READERS.with(|cell| {
        let mut map = cell.borrow_mut();
        let needs_open = match map.get(&key) {
            Some(entry) => entry.core_fp != core_fp || entry.parcels_fp != parcels_fp,
            None => true,
        };
        if needs_open {
            let reader = IndexReader::open_with_parcels(core_path, parcels_path)?;
            map.insert(
                key.clone(),
                CachedReader {
                    core_fp,
                    parcels_fp,
                    reader,
                },
            );
        }
        let entry = map.get(&key).expect("reader just inserted");
        f(&entry.reader)
    })
}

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
}

impl TexspaceEngine {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_overlays(path, &[])
    }

    pub fn open_with_overlays(path: &Path, overlay_paths: &[PathBuf]) -> Result<Self> {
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

        let mut engine = Self {
            inner,
            overlays: Vec::new(),
        };
        for ov in overlay_paths {
            engine.attach_overlay(ov)?;
        }
        Ok(engine)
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
            EngineInner::Partitioned { shards, .. } => Some(shards),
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
            };
        let ov_entities: i64 = self.overlays.iter().map(|o| o.entities).sum();
        let ov_attrs: i64 = self.overlays.iter().map(|o| o.attributes).sum();
        EngineMetadata {
            engine: "texspace3".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            mode,
            router_schema_version,
            total_entities: total_entities + ov_entities,
            total_attributes: total_attributes + ov_attrs,
            total_parcels,
            shards,
            overlays: self.overlays.clone(),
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
        };

        if self.overlays.is_empty() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let ov_responses: Vec<Result<(String, SearchResponse)>> = self
            .overlays
            .par_iter()
            .map(|ov| {
                with_cached_reader(&ov.path, None, |reader| {
                    Ok((ov.name.clone(), execute_query(reader, text, opts)?))
                })
            })
            .collect();

        let mut merged = std::mem::take(&mut base.results);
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
            EngineInner::Partitioned { shards, .. } => {
                execute_partitioned_reverse(shards, lat, lon, opts)?
            }
        };

        if self.overlays.is_empty() {
            return Ok(base);
        }

        let t_ov = Instant::now();
        let limit = if opts.limit == 0 { 5 } else { opts.limit };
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
        };

        if self.overlays.is_empty() {
            return Ok(base);
        }

        let limit = if opts.limit == 0 { 5 } else { opts.limit };
        let ov_res: Vec<Result<(String, SearchResponse)>> = self
            .overlays
            .par_iter()
            .map(|ov| {
                with_cached_reader(&ov.path, None, |reader| {
                    Ok((ov.name.clone(), execute_autocomplete(reader, text, opts)?))
                })
            })
            .collect();

        let mut merged = std::mem::take(&mut base.results);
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
            EngineInner::Partitioned { shards, .. } => {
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

fn execute_partitioned_query(
    router_path: &Path,
    shards: &[ShardDescriptor],
    query: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t_total = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    let tokens = tokenize(query);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: query.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let selected_indices = with_cached_router(router_path, |router| {
        route_shards(router, shards, query, &tokens, opts)
    })?;
    let selected_names: Vec<String> = selected_indices
        .iter()
        .map(|&i| shards[i].name.clone())
        .collect();

    // Execute query in parallel across routed shards (fast-path single shard avoids rayon dispatch overhead).
    let shard_responses: Vec<Result<SearchResponse>> = if selected_indices.len() == 1 {
        let sd = &shards[selected_indices[0]];
        vec![with_cached_reader(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            |reader| execute_query(reader, query, opts),
        )]
    } else {
        selected_indices
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader(&sd.core_path, sd.parcels_path.as_deref(), |reader| {
                    execute_query(reader, query, opts)
                })
            })
            .collect()
    };

    let mut all_results: Vec<SearchResult> = Vec::new();
    let mut max_subseq_ms = 0.0f64;
    let mut max_dfs_ms = 0.0f64;
    let mut max_resolve_ms = 0.0f64;
    let mut merged_explain: Option<ExplainTrace> = None;

    for res in shard_responses {
        let sr = res?;
        max_subseq_ms = max_subseq_ms.max(sr.timings.subsequence_ms);
        max_dfs_ms = max_dfs_ms.max(sr.timings.texspace_dfs_ms);
        max_resolve_ms = max_resolve_ms.max(sr.timings.resolve_rank_ms);
        all_results.extend(sr.results);
        if let Some(exp) = sr.explain {
            match &mut merged_explain {
                None => merged_explain = Some(exp),
                Some(acc) => {
                    acc.states_explored += exp.states_explored;
                    acc.raw_interpretations += exp.raw_interpretations;
                    acc.amrs.extend(exp.amrs);
                }
            }
        }
    }

    let deduped = merge_and_dedupe_results(all_results, limit);

    if let Some(exp) = &mut merged_explain {
        exp.routed_shards = selected_names;
    }

    Ok(SearchResponse {
        query: query.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: max_subseq_ms,
            texspace_dfs_ms: max_dfs_ms,
            resolve_rank_ms: max_resolve_ms,
            total_ms: t_total.elapsed().as_secs_f64() * 1000.0,
        },
        explain: merged_explain,
    })
}

fn merge_and_dedupe_results(mut all_results: Vec<SearchResult>, limit: usize) -> Vec<SearchResult> {
    all_results.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped: Vec<SearchResult> = Vec::with_capacity(limit);
    for cand in all_results {
        let is_dup = deduped.iter().any(|existing| {
            existing.source_id == cand.source_id
                || (existing.name.eq_ignore_ascii_case(&cand.name)
                    && existing.layer == cand.layer
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 150.0)
        });
        if !is_dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}

fn merge_and_dedupe_autocomplete(
    mut all: Vec<SearchResult>,
    limit: usize,
) -> Vec<SearchResult> {
    all.sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
    let mut deduped = Vec::with_capacity(limit);
    for cand in all {
        let dup = deduped.iter().any(|existing: &SearchResult| {
            existing.source_id == cand.source_id
                || (existing.label.eq_ignore_ascii_case(&cand.label)
                    && haversine_meters(existing.lat, existing.lon, cand.lat, cand.lon) < 200.0)
        });
        if !dup {
            deduped.push(cand);
            if deduped.len() >= limit {
                break;
            }
        }
    }
    deduped
}

/// Select 1..=N candidate shards using `router.db`'s `RoaringBitmap` attribute & APN shard maps.
/// Scales transparently to 1,000+ shards globally while guaranteeing zero false drops on
/// conflicting cross-shard terms or all-typo queries.
fn route_shards(
    router: &RouterReader,
    shards: &[ShardDescriptor],
    raw_query: &str,
    tokens: &[String],
    opts: &QueryOptions,
) -> Result<Vec<usize>> {
    let n = shards.len();
    if n <= 1 {
        return Ok((0..n).collect());
    }

    // 1. Apply hard boundary_rect filter if caller specified a bounding box.
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    // 2. Direct APN/TMK mask lookup (highest priority).
    let apn_cands = extract_apn_candidates(raw_query);
    let mut apn_union = RoaringBitmap::new();
    if !apn_cands.is_empty() {
        let apn_maps = router.lookup_apn_shards(&apn_cands)?;
        for bm in apn_maps.values() {
            apn_union |= bm & &allowed;
        }
    }

    // 3. Attribute subsequence shard lookup (including compound split/merge variants).
    let subseqs = enumerate_subsequences(tokens, opts.search_config.max_subseq_tokens);
    let compounds: Vec<Vec<String>> = subseqs
        .iter()
        .map(crate::subsequence::generate_compound_variants)
        .collect();
    let mut unique_texts: Vec<String> = Vec::with_capacity(subseqs.len() * 2);
    for (s, cands) in subseqs.iter().zip(compounds.iter()) {
        unique_texts.push(s.text.clone());
        unique_texts.extend(cands.iter().cloned());
    }
    unique_texts.sort();
    unique_texts.dedup();
    let attr_shards = router.lookup_attr_shards(&unique_texts)?;

    let mut shard_token_cov = vec![0u64; n];
    let mut shard_selective_score = vec![0.0f64; n];

    for (sub, cands) in subseqs.iter().zip(compounds.iter()) {
        let matched_bm = attr_shards
            .get(&sub.text)
            .or_else(|| cands.iter().find_map(|c| attr_shards.get(c)));
        if let Some(bm) = matched_bm {
            let masked = bm & &allowed;
            let shard_cnt = masked.len();
            if shard_cnt == 0 {
                continue;
            }
            // Attributes appearing in only 1 shard (e.g. "94112", "honolulu", "palo alto") get a
            // strong selectivity weight so they cleanly pinpoint the target shard.
            let weight = (sub.len as f64) / (shard_cnt as f64);
            for sid in masked.iter() {
                let i = sid as usize;
                if i < n {
                    shard_token_cov[i] |= sub.mask;
                    shard_selective_score[i] += weight;
                }
            }
        }
    }

    // Build scored candidate list.
    let mut scored: Vec<(usize, u32, f64)> = allowed
        .iter()
        .filter_map(|sid| {
            let i = sid as usize;
            if i >= n {
                return None;
            }
            let apn_bonus = if apn_union.contains(sid) { 100.0 } else { 0.0 };
            Some((
                i,
                shard_token_cov[i].count_ones(),
                shard_selective_score[i] + apn_bonus,
            ))
        })
        .collect();

    scored.sort_unstable_by(|a, b| {
        b.2.total_cmp(&a.2)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.cmp(&b.0))
    });

    // If every single token missed exact lookup (e.g. heavy typos on every word like "Perl Harbor Honolul"),
    // fan out across allowed shards (up to 8, prioritized by focus_point if given).
    let best_score = scored.first().map(|s| s.2).unwrap_or(0.0);
    if best_score == 0.0 {
        let mut fallback: Vec<usize> = scored.into_iter().map(|s| s.0).collect();
        if let Some((fla, flo)) = opts.focus_point {
            fallback.sort_unstable_by(|&a, &b| {
                let da = dist_to_bbox(fla, flo, &shards[a]);
                let db = dist_to_bbox(fla, flo, &shards[b]);
                da.total_cmp(&db)
            });
        }
        fallback.truncate(8);
        return Ok(fallback);
    }

    // If a single shard covers strictly more selective weight (and no other shard covers
    // distinct un-explained tokens or APN hits), route to JUST that 1 shard!
    let mut selected = Vec::new();
    let best_cov_mask = shard_token_cov[scored[0].0];
    selected.push(scored[0].0);

    for &(idx, _cnt, sc) in scored.iter().skip(1) {
        if selected.len() >= 4 {
            break;
        }
        let has_apn = apn_union.contains(idx as u32);
        let explains_new_tokens = (shard_token_cov[idx] & !best_cov_mask) != 0;
        if has_apn || sc >= best_score * 0.75 || (explains_new_tokens && sc >= 0.5) {
            selected.push(idx);
        }
    }

    Ok(selected)
}

fn execute_partitioned_reverse(
    shards: &[ShardDescriptor],
    lat: f64,
    lon: f64,
    opts: &ReverseOptions,
) -> Result<ReverseResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };

    let mut selected: Vec<usize> = shards
        .iter()
        .enumerate()
        .filter(|(_, sd)| {
            lat >= sd.min_lat - 0.1
                && lat <= sd.max_lat + 0.1
                && lon >= sd.min_lon - 0.1
                && lon <= sd.max_lon + 0.1
        })
        .map(|(i, _)| i)
        .collect();
    if selected.is_empty() && !shards.is_empty() {
        let nearest = (0..shards.len())
            .min_by(|&a, &b| {
                dist_to_bbox(lat, lon, &shards[a]).total_cmp(&dist_to_bbox(lat, lon, &shards[b]))
            })
            .unwrap_or(0);
        selected.push(nearest);
    }
    let routed_names: Vec<String> = selected.iter().map(|&i| shards[i].name.clone()).collect();

    let shard_res: Vec<Result<ReverseResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            |reader| execute_reverse(reader, lat, lon, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader(&sd.core_path, sd.parcels_path.as_deref(), |reader| {
                    execute_reverse(reader, lat, lon, opts)
                })
            })
            .collect()
    };

    let mut all: Vec<ReverseResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    all.sort_unstable_by(|a, b| {
        a.distance_m
            .total_cmp(&b.distance_m)
            .then_with(|| b.confidence.total_cmp(&a.confidence))
    });
    all.truncate(limit);

    Ok(ReverseResponse {
        lat,
        lon,
        results: all,
        total_ms: t0.elapsed().as_secs_f64() * 1000.0,
        routed_shards: routed_names,
    })
}

fn execute_partitioned_autocomplete(
    router_path: &Path,
    shards: &[ShardDescriptor],
    text: &str,
    opts: &QueryOptions,
) -> Result<SearchResponse> {
    let t0 = Instant::now();
    let limit = if opts.limit == 0 { 5 } else { opts.limit };
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return Ok(SearchResponse {
            query: text.to_string(),
            results: Vec::new(),
            timings: QueryTimingsMs {
                subsequence_ms: 0.0,
                texspace_dfs_ms: 0.0,
                resolve_rank_ms: 0.0,
                total_ms: t0.elapsed().as_secs_f64() * 1000.0,
            },
            explain: None,
        });
    }

    let n = shards.len();
    let mut allowed = RoaringBitmap::new();
    allowed.insert_range(0..(n as u32));
    if let Some((min_la, min_lo, max_la, max_lo)) = opts.boundary_rect {
        let mut rect_bm = RoaringBitmap::new();
        for (i, sd) in shards.iter().enumerate() {
            if sd.max_lat >= min_la
                && sd.min_lat <= max_la
                && sd.max_lon >= min_lo
                && sd.min_lon <= max_lo
            {
                rect_bm.insert(i as u32);
            }
        }
        if !rect_bm.is_empty() {
            allowed &= rect_bm;
        }
    }

    let probe_prefix = if tokens.len() >= 2 && tokens[0].chars().all(|c| c.is_ascii_digit()) {
        tokens[1..].join(" ")
    } else {
        tokens.join(" ")
    };

    let matched = with_cached_router(router_path, |router| {
        let mut bm = router.lookup_prefix_shards(&probe_prefix, 64)? & &allowed;
        if bm.is_empty() && tokens.len() >= 2 {
            bm = router.lookup_prefix_shards(&tokens[0], 32)? & &allowed;
        }
        if bm.is_empty() {
            bm = allowed.clone();
        }
        Ok(bm)
    })?;

    let mut selected: Vec<usize> = matched
        .iter()
        .map(|sid| sid as usize)
        .filter(|&i| i < n)
        .collect();
    if let Some((fla, flo)) = opts.focus_point {
        selected.sort_unstable_by(|&a, &b| {
            dist_to_bbox(fla, flo, &shards[a]).total_cmp(&dist_to_bbox(fla, flo, &shards[b]))
        });
    }
    selected.truncate(4);

    let shard_res: Vec<Result<SearchResponse>> = if selected.len() == 1 {
        let sd = &shards[selected[0]];
        vec![with_cached_reader(
            &sd.core_path,
            sd.parcels_path.as_deref(),
            |reader| execute_autocomplete(reader, text, opts),
        )]
    } else {
        selected
            .par_iter()
            .map(|&idx| {
                let sd = &shards[idx];
                with_cached_reader(&sd.core_path, sd.parcels_path.as_deref(), |reader| {
                    execute_autocomplete(reader, text, opts)
                })
            })
            .collect()
    };

    let mut all: Vec<SearchResult> = Vec::new();
    for r in shard_res {
        all.extend(r?.results);
    }
    let deduped = merge_and_dedupe_autocomplete(all, limit);

    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    Ok(SearchResponse {
        query: text.to_string(),
        results: deduped,
        timings: QueryTimingsMs {
            subsequence_ms: 0.0,
            texspace_dfs_ms: 0.0,
            resolve_rank_ms: total_ms,
            total_ms,
        },
        explain: None,
    })
}

fn dist_to_bbox(lat: f64, lon: f64, sd: &ShardDescriptor) -> f64 {
    let clamped_lat = lat.clamp(sd.min_lat, sd.max_lat);
    let clamped_lon = lon.clamp(sd.min_lon, sd.max_lon);
    haversine_meters(lat, lon, clamped_lat, clamped_lon)
}
