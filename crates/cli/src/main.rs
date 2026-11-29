mod eval;
mod serve;

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use texspace_engine::{
    to_pelias_geojson, to_pelias_reverse_geojson, QueryOptions, ReverseOptions, TexspaceEngine,
};
use texspace_index::shard::build_router_db;
use texspace_index::{BuildConfig, IndexBuilder, IndexReader, RouterReader, ShardInput};
use texspace_ingest::{
    buildings, geonames, oa, osm, overture, parcels, wof, Layer, RawAddress, RawEntity, RawParcel,
};
use texspace_text::is_bare_street_affix;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "texspace",
    version,
    about = "TEXSPACE spatial location search engine (Rust + Pelias + S2 + SQLite)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Build a SQLite TEXSPACE core index (monolithic or regional shard) from Pelias data sources.
    Build {
        /// Output SQLite database path (e.g. data/index/shards/ca/core.db)
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Who's On First SQLite database (admin + postalcodes)
        #[arg(long)]
        wof: Option<PathBuf>,

        /// OpenStreetMap PBF file(s) (repeatable)
        #[arg(long)]
        osm: Vec<PathBuf>,

        /// OpenAddresses / EAS CSV file(s) or directory(ies)
        #[arg(long)]
        oa: Vec<PathBuf>,

        /// Optional inline parcel files (for single-file DBs; for partitioned DBs use `build-parcels`)
        #[arg(long)]
        parcels: Vec<PathBuf>,

        /// GeoNames TSV file (filtered to major natural features & landmarks)
        #[arg(long)]
        geonames: Option<PathBuf>,

        /// Overture Maps Places TSV file(s) (exported via `scripts/fetch_overture_ca_hi.py`)
        #[arg(long)]
        overture_places: Vec<PathBuf>,

        /// Optional bounding box filter (min_lat,min_lon,max_lat,max_lon) for building a regional shard
        #[arg(long)]
        bbox: Option<String>,

        /// Maximum S2 cells per attribute footprint before adaptive coarsening
        #[arg(long, default_value_t = 512)]
        max_attr_cells: usize,

        /// Skip running quick audit report after build
        #[arg(long)]
        no_audit: bool,
    },

    /// Build a vertically partitioned `parcels.db` linked against streets in an existing `core.db`.
    BuildParcels {
        /// Existing shard `core.db` to link parcel situs streets against
        #[arg(long)]
        core: PathBuf,

        /// Parcel CSV (WKT) or GeoJSON file(s) / directory(ies)
        #[arg(long)]
        parcels: Vec<PathBuf>,

        /// Output `parcels.db` path (e.g. data/index/shards/ca/parcels.db)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Build a vertically partitioned S2-clustered `buildings.db` sidecar for Tier-2.5 rooftop snapping.
    BuildBuildings {
        /// Building rooftop TSV file(s) (`lat\tlon\tarea_m2`, e.g. from `scripts/fetch_overture_buildings.py`)
        #[arg(long)]
        buildings: Vec<PathBuf>,

        /// Output `buildings.db` path (e.g. data/index/shards/ca/buildings.db)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Build a lightweight global `router.db` indexing attribute & APN shard bitmasks across shards.
    BuildRouter {
        /// Partitioned index directory containing `shards/*/core.db` (writes `<dir>/router.db`)
        #[arg(long)]
        dir: PathBuf,

        /// Optional custom output path for router.db (defaults to `<dir>/router.db`)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },

    /// Inspect index size, source/layer breakdown, and highest-cardinality attributes.
    Audit {
        /// Path to SQLite index or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Number of top attributes to display
        #[arg(long, default_value_t = 20)]
        top: usize,

        /// Enforce data-hygiene assertions (non-zero exit if violations are found)
        #[arg(long)]
        check: bool,
    },

    /// Geocode a single freeform or structured text query (supports single DB or partitioned index).
    Query {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Query text (e.g. "4865 Mission St, San Francisco, CA 94112")
        text: String,

        /// Max number of results to return
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Show routed shards, AMRs, DFS states explored, and latency breakdown
        #[arg(long)]
        explain: bool,

        /// Output raw JSON SearchResponse
        #[arg(long)]
        json: bool,

        /// Output Pelias-compatible GeoJSON FeatureCollection
        #[arg(long)]
        pelias: bool,

        /// Optional soft focus bias latitude
        #[arg(long)]
        focus_lat: Option<f64>,

        /// Optional soft focus bias longitude
        #[arg(long)]
        focus_lon: Option<f64>,

        /// Optional hard bounding box filter: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        bbox: Option<String>,
    },

    /// Reverse-geocode a coordinate `(lat, lon)` -> Parcel PIP -> Address -> POI/Street -> WOF Hierarchy.
    Reverse {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Latitude in decimal degrees
        #[arg(long, allow_hyphen_values = true)]
        lat: f64,

        /// Longitude in decimal degrees
        #[arg(long, allow_hyphen_values = true)]
        lon: f64,

        /// Max number of results to return
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Max search radius in meters
        #[arg(long, default_value_t = 2500.0)]
        radius_m: f64,

        /// Output raw JSON ReverseResponse
        #[arg(long)]
        json: bool,

        /// Output Pelias-compatible `/v1/reverse` GeoJSON FeatureCollection
        #[arg(long)]
        pelias: bool,
    },

    /// Sub-3ms typeahead / autocomplete with optional viewport/focus bias.
    Autocomplete {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Partial prefix text (e.g. "4865 Miss", "San Fran", "Golden G")
        text: String,

        /// Max number of suggestions to return
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Output raw JSON SearchResponse
        #[arg(long)]
        json: bool,

        /// Output Pelias-compatible `/v1/autocomplete` GeoJSON FeatureCollection
        #[arg(long)]
        pelias: bool,

        /// Optional viewport focus latitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lat: Option<f64>,

        /// Optional viewport focus longitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lon: Option<f64>,

        /// Optional hard bounding box filter: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        bbox: Option<String>,
    },

    /// Interactive CLI prompt for testing queries quickly against an index or router.
    Repl {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Max number of results per query
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Show explain trace for each query
        #[arg(long)]
        explain: bool,
    },

    /// Evaluate accuracy (<50m / <250m / <2.5km / <10km), MRR, and latency with optional baseline gate.
    Eval {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Path to ground-truth JSON fixture (e.g. eval/ca_hi_benchmark.json)
        #[arg(long)]
        queries: PathBuf,

        /// Consider top-k results for bucket metrics (paper uses 3; top-1 always reported too)
        #[arg(long, default_value_t = 3)]
        top_k: usize,

        /// Save current run results as a regression baseline JSON
        #[arg(long)]
        save_baseline: Option<PathBuf>,

        /// Compare against a saved baseline JSON and fail if accuracy regresses
        #[arg(long)]
        baseline: Option<PathBuf>,

        /// Max allowed accuracy drop (percentage points) before failing baseline gate
        #[arg(long, default_value_t = 1.0)]
        max_drop_pct: f64,

        /// Print per-query breakdown
        #[arg(long, short = 'v')]
        verbose: bool,
    },

    /// Start a Pelias-compatible HTTP geocoding server (/v1/search).
    Serve {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        #[arg(long, default_value_t = 4000)]
        port: u16,
    },

    /// Geocode NDJSON queries from stdin (`{"id":"...","query":"..."}`) using one warm engine.
    Batch {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Max number of results per query
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Include 20-dimensional GBDT ranking feature vector per candidate (for offline LTR training)
        #[arg(long)]
        dump_features: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Build {
            out,
            wof: wof_path,
            osm: osm_paths,
            oa: oa_paths,
            parcels: parcel_paths,
            geonames: gn_path,
            overture_places,
            bbox,
            max_attr_cells,
            no_audit,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let mut entities: Vec<RawEntity> = Vec::new();
            let mut addresses: Vec<RawAddress> = Vec::new();
            let mut parcel_rows: Vec<RawParcel> = Vec::new();

            if let Some(p) = wof_path {
                entities.extend(wof::read_wof_sqlite(&p)?);
            }
            for p in osm_paths {
                let mut res = osm::read_osm_pbf(&p)?;
                entities.append(&mut res.entities);
                addresses.append(&mut res.addresses);
            }
            for p in oa_paths {
                addresses.extend(oa::read_openaddresses_dir(&p)?);
            }
            for p in parcel_paths {
                parcel_rows.extend(parcels::read_parcels_path(&p)?);
            }
            if let Some(p) = gn_path {
                entities.extend(geonames::read_geonames_tsv(&p)?);
            }
            for p in overture_places {
                entities.extend(overture::read_overture_places_tsv(&p)?);
            }

            if let Some((min_la, min_lo, max_la, max_lo)) = bbox_filter {
                let in_box = |la: f64, lo: f64| {
                    la >= min_la && la <= max_la && lo >= min_lo && lo <= max_lo
                };
                // Keep all Country entities so WOF hierarchy labels (`US`) resolve cleanly,
                // plus any Region/County/Locality/etc. whose centroid lies inside the shard bbox.
                entities.retain(|e| e.layer == Layer::Country || in_box(e.lat, e.lon));
                addresses.retain(|a| in_box(a.lat, a.lon));
                parcel_rows.retain(|p| in_box(p.lat, p.lon));
            }

            let config = BuildConfig {
                max_attr_cells,
                ..BuildConfig::default()
            };
            let report = IndexBuilder::new(config).build(&out, entities, addresses, parcel_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB)",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0)
            );
            println!(
                "  entities={}  attributes={}  trigrams={}  cell_links={}  addresses={}  parcels={} (linked={})",
                report.entities,
                report.attributes,
                report.trigrams,
                report.attr_entity_cells,
                report.addresses,
                report.parcels,
                report.parcels_linked
            );

            if !no_audit {
                let reader = IndexReader::open(&out)?;
                let audit = reader.audit(&out, 15)?;
                print_audit(&audit);
            }
        }

        Commands::BuildParcels {
            core,
            parcels: parcel_paths,
            out,
        } => {
            let mut parcel_rows = Vec::new();
            for p in parcel_paths {
                parcel_rows.extend(parcels::read_parcels_path(&p)?);
            }
            let report = IndexBuilder::build_parcels_db(&core, &out, parcel_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB) — parcels={} (linked_to_streets={})",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0),
                report.parcels,
                report.parcels_linked
            );
        }

        Commands::BuildBuildings {
            buildings: bld_paths,
            out,
        } => {
            let mut bld_rows = Vec::new();
            for p in bld_paths {
                bld_rows.extend(buildings::read_buildings_tsv(&p)?);
            }
            let report = IndexBuilder::build_buildings_db(&out, &bld_rows)?;
            println!(
                "\nBuilt {} in {:.2}s ({:.2} MB) — buildings={}",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0),
                report.buildings
            );
        }

        Commands::BuildRouter { dir, out } => {
            let shards_dir = dir.join("shards");
            let mut inputs = Vec::new();
            if shards_dir.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
                    .filter_map(|e| e.ok())
                    .collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let sdir = entry.path();
                    if !sdir.is_dir() {
                        continue;
                    }
                    let core = sdir.join("core.db");
                    if !core.exists() {
                        continue;
                    }
                    let parcels_db = sdir.join("parcels.db");
                    let name = entry.file_name().to_string_lossy().into_owned();
                    inputs.push(ShardInput {
                        name,
                        core_path: core,
                        parcels_path: parcels_db.exists().then_some(parcels_db),
                    });
                }
            }
            let out_path = out.unwrap_or_else(|| dir.join("router.db"));
            let report = build_router_db(&inputs, &out_path)?;
            println!(
                "\nBuilt router {} in {:.2}s ({:.2} MB)",
                out_path.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0)
            );
            println!(
                "  shards={}  distinct_attributes={}  distinct_apns={}",
                report.shards, report.distinct_attributes, report.distinct_apns
            );
        }

        Commands::Audit { db, top, check } => {
            if let Some(router_path) = RouterReader::resolve_router_path(&db) {
                let router = RouterReader::open(&router_path)?;
                println!(
                    "=== Partitioned Index Router ({}, {} shards) ===",
                    router_path.display(),
                    router.shards().len()
                );
                for sd in router.shards() {
                    println!(
                        "\n--- Shard [{}] ({}) ---",
                        sd.name,
                        sd.core_path.display()
                    );
                    let reader = IndexReader::open_with_parcels(
                        &sd.core_path,
                        sd.parcels_path.as_deref(),
                    )?;
                    let report = reader.audit(&sd.core_path, top)?;
                    print_audit(&report);
                    if check {
                        check_audit_invariants(&report, &sd.name)?;
                    }
                }
            } else {
                let reader = IndexReader::open(&db)?;
                let report = reader.audit(&db, top)?;
                print_audit(&report);
                if check {
                    check_audit_invariants(&report, "index")?;
                }
            }
        }

        Commands::Query {
            db,
            text,
            limit,
            explain,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            let engine = TexspaceEngine::open(&db)?;
            let opts = QueryOptions {
                limit,
                focus_point: focus_lat.zip(focus_lon),
                boundary_rect: parse_bbox(bbox.as_deref())?,
                explain,
                ..QueryOptions::default()
            };
            let resp = engine.query(&text, &opts)?;
            if pelias {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_pelias_geojson(&resp))?
                );
            } else if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print_search_response(&resp);
            }
        }

        Commands::Reverse {
            db,
            lat,
            lon,
            limit,
            radius_m,
            json,
            pelias,
        } => {
            let engine = TexspaceEngine::open(&db)?;
            let opts = ReverseOptions {
                limit,
                max_radius_m: radius_m,
            };
            let resp = engine.reverse(lat, lon, &opts)?;
            if pelias {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_pelias_reverse_geojson(&resp))?
                );
            } else if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!(
                    "Reverse ({:.5}, {:.5}) [{:.2} ms | shards={:?}]",
                    resp.lat, resp.lon, resp.total_ms, resp.routed_shards
                );
                for (i, r) in resp.results.iter().enumerate() {
                    let apn = r
                        .apn
                        .as_deref()
                        .map(|a| format!(" apn={a}"))
                        .unwrap_or_default();
                    println!(
                        "  {}. {} [{}/{}: {}]  ({:.5}, {:.5})  dist={:.1}m conf={:.2}{}",
                        i + 1,
                        r.label,
                        r.source.as_str(),
                        r.layer.as_str(),
                        r.match_type,
                        r.lat,
                        r.lon,
                        r.distance_m,
                        r.confidence,
                        apn
                    );
                }
            }
        }

        Commands::Autocomplete {
            db,
            text,
            limit,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            let engine = TexspaceEngine::open(&db)?;
            let opts = QueryOptions {
                limit,
                focus_point: focus_lat.zip(focus_lon),
                boundary_rect: parse_bbox(bbox.as_deref())?,
                ..QueryOptions::default()
            };
            let resp = engine.autocomplete(&text, &opts)?;
            if pelias {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_pelias_geojson(&resp))?
                );
            } else if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print_search_response(&resp);
            }
        }

        Commands::Repl { db, limit, explain } => {
            let engine = TexspaceEngine::open(&db)?;
            println!(
                "texspace REPL (db={}). Enter a query or Ctrl-D to quit.",
                db.display()
            );
            let stdin = io::stdin();
            let mut stdout = io::stdout();
            loop {
                print!("\ntexspace> ");
                stdout.flush()?;
                let mut line = String::new();
                if stdin.lock().read_line(&mut line)? == 0 {
                    break;
                }
                let q = line.trim();
                if q.is_empty() {
                    continue;
                }
                let opts = QueryOptions {
                    limit,
                    explain,
                    ..QueryOptions::default()
                };
                match engine.query(q, &opts) {
                    Ok(resp) => print_search_response(&resp),
                    Err(e) => eprintln!("Error: {e:#}"),
                }
            }
        }

        Commands::Eval {
            db,
            queries,
            top_k,
            save_baseline,
            baseline,
            max_drop_pct,
            verbose,
        } => {
            eval::run_eval(
                &db,
                &queries,
                top_k,
                save_baseline.as_deref(),
                baseline.as_deref(),
                max_drop_pct,
                verbose,
            )?;
        }

        Commands::Serve { db, host, port } => {
            serve::run_server(db, &host, port).await?;
        }

        Commands::Batch {
            db,
            limit,
            dump_features,
        } => {
            let engine = TexspaceEngine::open(&db)?;
            let opts = QueryOptions {
                limit,
                include_features: dump_features,
                ..QueryOptions::default()
            };
            let stdin = io::stdin();
            let mut stdout = io::BufWriter::new(io::stdout().lock());
            for line in stdin.lock().lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let req: serde_json::Value = serde_json::from_str(trimmed)?;
                let id = req.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let query = req.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let resp = engine.query(query, &opts)?;
                let out = serde_json::json!({
                    "id": id,
                    "query": query,
                    "total_ms": resp.timings.total_ms,
                    "dfs_ms": resp.timings.texspace_dfs_ms,
                    "results": resp.results,
                });
                serde_json::to_writer(&mut stdout, &out)?;
                writeln!(stdout)?;
            }
            stdout.flush()?;
        }
    }

    Ok(())
}

fn check_audit_invariants(r: &texspace_index::AuditReport, label: &str) -> Result<()> {
    if r.total_entities == 0 || r.total_attributes == 0 {
        bail!("[audit-check FAIL] {label}: empty index");
    }
    for (norm, ec, _) in &r.top_by_entity_count {
        if is_bare_street_affix(norm) {
            bail!(
                "[audit-check FAIL] {label}: bare street suffix '{norm}' appeared in top attributes (entities={ec})"
            );
        }
    }
    println!("[audit-check PASS] {label} hygiene invariants OK");
    Ok(())
}

fn parse_bbox(s: Option<&str>) -> Result<Option<(f64, f64, f64, f64)>> {
    let Some(raw) = s else {
        return Ok(None);
    };
    let parts: Vec<f64> = raw
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()?;
    anyhow::ensure!(
        parts.len() == 4,
        "bbox must be 4 comma-separated floats: min_lat,min_lon,max_lat,max_lon"
    );
    Ok(Some((parts[0], parts[1], parts[2], parts[3])))
}

fn print_search_response(resp: &texspace_engine::SearchResponse) {
    println!(
        "Query: \"{}\" ({:.2} ms total | subseq={:.2}ms dfs={:.2}ms resolve={:.2}ms)",
        resp.query,
        resp.timings.total_ms,
        resp.timings.subsequence_ms,
        resp.timings.texspace_dfs_ms,
        resp.timings.resolve_rank_ms,
    );

    if let Some(exp) = &resp.explain {
        println!(
            "  Explain: shards={:?} | tokens={:?} | amrs={} | dfs_states={} | raw_interps={}",
            exp.routed_shards,
            exp.tokens,
            exp.amrs.len(),
            exp.states_explored,
            exp.raw_interpretations
        );
        for a in exp.amrs.iter().take(15) {
            println!(
                "    AMR {:<20} -> {:<20} score={:.2} idf={:.2} ents={} cells={} {}",
                format!("\"{}\"", a.subseq),
                format!("\"{}\"", a.matched_attr),
                a.text_score,
                a.idf,
                a.entity_count,
                a.footprint_cells,
                if a.exact { "[exact]" } else { "[fuzzy]" }
            );
        }
    }

    if resp.results.is_empty() {
        println!("  (no results)");
        return;
    }

    for (i, r) in resp.results.iter().enumerate() {
        let apn_tag = match &r.apn {
            Some(a) => format!(" apn={a}"),
            None => String::new(),
        };
        let poly_tag = if r.parcel_geometry.is_some() {
            " +poly"
        } else {
            ""
        };
        println!(
            "  {}. {} [{}/{}: {}{}{}]  ({:.5}, {:.5})  score={:.2} conf={:.2}  matched={:?}",
            i + 1,
            r.label,
            r.source.as_str(),
            r.layer.as_str(),
            r.match_type,
            apn_tag,
            poly_tag,
            r.lat,
            r.lon,
            r.score,
            r.confidence,
            r.matched_attributes
        );
    }
}

fn print_audit(r: &texspace_index::AuditReport) {
    println!("\n=== TEXSPACE Index Audit ({:.2} MB) ===", r.db_size_mb);
    println!(
        "Totals: entities={} attributes={} trigrams={} cell_links={} addresses={} parcels={} (linked={})",
        r.total_entities,
        r.total_attributes,
        r.total_trigrams,
        r.total_attr_entity_cells,
        r.total_addresses,
        r.total_parcels,
        r.linked_parcels
    );
    println!("\nBy Source:");
    for (s, c) in &r.by_source {
        println!("  {s:<16} {c:>10}");
    }
    println!("\nBy Layer:");
    for (l, c) in &r.by_layer {
        println!("  {l:<16} {c:>10}");
    }
    println!("\nTop Attributes by Entity Count:");
    for (norm, ec, cc) in &r.top_by_entity_count {
        println!("  {norm:<28} entities={ec:>7} cells={cc:>4}");
    }
    println!("\nTop Attributes by Footprint Cell Count:");
    for (norm, ec, cc) in &r.top_by_cell_count {
        println!("  {norm:<28} cells={cc:>4} entities={ec:>7}");
    }
}
