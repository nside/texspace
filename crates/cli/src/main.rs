mod eval;
mod mcp;
mod osm_sync;
mod serve;

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use rayon::prelude::*;
use texspace_engine::{
    parse_relational_query, to_compact_nearby_json, to_compact_reverse_json,
    to_compact_search_json, to_compact_structured_json, to_pelias_geojson,
    to_pelias_nearby_geojson, to_pelias_reverse_geojson, to_pelias_structured_geojson,
    CardinalDirection, NearbyQuery, QueryOptions, RankingProfile, ReverseOptions, StructuredQuery,
    TexspaceEngine,
};
use texspace_index::shard::{build_router_db, enrich_shard_with_geonames};
use texspace_index::{
    build_metro_pack, build_world_base_pack, BuildConfig, GeoIpBuilder, GeoIpReader, IndexBuilder,
    IndexReader, MetroPackConfig, MobileAddressMode, RouterReader, ShardInput, TimezoneBuilder,
    TimezoneReader, WorldBaseConfig,
};
use texspace_ingest::{
    buildings, geonames, oa, osm, overlay, overture, parcels, wof, Layer, RawAddress, RawEntity,
    RawParcel,
};
use texspace_text::is_bare_street_affix;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "texspace",
    version,
    about = "TEXSPACE spatial location search engine (Rust + S2 + SQLite + MCP)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum PackMobileMode {
    /// Extract a slimmed city/metro offline pack for an arbitrary bounding box directly from existing shards.
    Metro {
        /// Source shard (`core.db`) or partitioned planet directory containing `router.db`
        #[arg(long)]
        from: PathBuf,

        /// Pack identifier stored in SQLite `meta` (e.g. `sf_bay`, `london`, `nyc_metro`)
        #[arg(long)]
        id: String,

        /// Bounding box `min_lat,min_lon,max_lat,max_lon` (WGS84 decimal degrees)
        #[arg(long, allow_hyphen_values = true)]
        bbox: String,

        /// Output SQLite pack path (e.g. `mobile_packs/sf_bay.db`)
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Address storage strategy: `full`, `compact` (default, ~60% smaller with <=15m deviation), or `none`
        #[arg(long, default_value = "compact")]
        address_mode: String,

        /// Maximum chord deviation in meters for `compact` rooftop thinning
        #[arg(long, default_value_t = 15.0)]
        max_deviation_m: f64,

        /// Periodic anchor stride per parity for `compact` rooftop thinning
        #[arg(long, default_value_t = 4)]
        anchor_stride: usize,
    },

    /// Build a single compact worldwide base gazetteer (`world_base.db`) with global countries,
    /// regions, counties, cities, IATA airports, and iconic landmarks.
    WorldBase {
        /// Source partitioned planet directory containing `router.db`
        #[arg(long)]
        from: PathBuf,

        /// Output SQLite pack path (e.g. `mobile_packs/world_base.db`)
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Minimum popularity threshold for global cities/towns (`Locality`)
        #[arg(long, default_value_t = 0.56)]
        min_locality_pop: f64,

        /// Minimum popularity threshold for global landmarks & IATA airports (`Landmark`)
        #[arg(long, default_value_t = 0.75)]
        min_landmark_pop: f64,

        /// Also include global `PostalCode` entities (increases size substantially)
        #[arg(long)]
        include_postcodes: bool,
    },
}

fn parse_bbox_arg(raw: &str) -> Result<(f64, f64, f64, f64)> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|p| p.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("invalid bbox '{}': expected min_lat,min_lon,max_lat,max_lon", raw))?;
    if parts.len() != 4 {
        bail!("invalid bbox '{}': expected 4 comma-separated floats", raw);
    }
    Ok((parts[0], parts[1], parts[2], parts[3]))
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

        /// Overture Maps Places TSV file(s) (exported via `scripts/fetch_overture_ca_hi.py` or `scripts/build_global.py`)
        #[arg(long)]
        overture_places: Vec<PathBuf>,

        /// Overture Maps Divisions TSV file(s) (`id\tsubtype\tname\talt_names\tshortcode\tcountry\tregion\tpopulation\tlat\tlon\twkt`)
        #[arg(long)]
        overture_divisions: Vec<PathBuf>,

        /// Overture Maps Roads TSV file(s) (`name\talt_names\tclass\tlat\tlon\twkt`)
        #[arg(long)]
        overture_roads: Vec<PathBuf>,

        /// Overture-synthesized PostalCodes TSV file(s)
        #[arg(long)]
        overture_postcodes: Vec<PathBuf>,

        /// Optional bounding box filter (min_lat,min_lon,max_lat,max_lon) for building a regional shard
        #[arg(long, allow_hyphen_values = true)]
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

        /// Parcel CSV/TSV/GeoJSON/NDJSON (plain or `.gz`) file(s) or directory(ies)
        #[arg(long)]
        parcels: Vec<PathBuf>,

        /// Optional bounding box filter (min_lat,min_lon,max_lat,max_lon)
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,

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

    /// Build a lightweight mountable private overlay SQLite shard from custom CSV/TSV sites.
    BuildOverlay {
        /// Input CSV or TSV file(s) with headers `name,lat,lon[,layer,aliases,id,locality,region,postcode,popularity]`
        #[arg(long, short = 'i', required = true)]
        input: Vec<PathBuf>,

        /// Output overlay SQLite database path (e.g. overlays/depots.db)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Build a compact offline SQLite `geoip.db` (IPv4 + IPv6 + ASN/org) from DB-IP City Lite CSV + IPtoASN TSV.
    BuildGeoip {
        /// Path to uncompressed DB-IP City Lite CSV (`ip_start,ip_end,continent,country,region,city,lat,lon`)
        #[arg(long)]
        city_csv: PathBuf,

        /// Optional path to uncompressed IPtoASN TSV (`start_ip\tend_ip\tasn\tcountry\torg`)
        #[arg(long)]
        asn_tsv: Option<PathBuf>,

        /// Output SQLite `geoip.db` path (e.g. `data/global/geoip.db`)
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Source attribution label stored in `meta`
        #[arg(long, default_value = "DB-IP City Lite + IPtoASN")]
        source: String,
    },

    /// Offline sub-millisecond IPv4/IPv6 geolocation and ASN lookup.
    Geoip {
        /// Optional path to geocoding index directory (auto-discovers `<db>/geoip.db` and enriches missing cities)
        #[arg(long)]
        db: Option<PathBuf>,

        /// Explicit path to `geoip.db` SQLite file (overrides auto-discovery from `--db`)
        #[arg(long)]
        geoip: Option<PathBuf>,

        /// IPv4 or IPv6 address(es) to geolocate (reads one IP per line from stdin when omitted)
        ips: Vec<String>,

        /// Emit JSON output (NDJSON for multiple IPs)
        #[arg(long)]
        json: bool,
    },

    /// Build a compact offline SQLite `tz.db` (IANA timezone boundaries + embedded TZif v2/v3 rules).
    BuildTz {
        /// Path to TSV file (`tzid\twkt`) exported from `timezone-boundary-builder`
        #[arg(long)]
        tsv: PathBuf,

        /// Optional directory of compiled IANA TZif zoneinfo files (defaults to `/usr/share/zoneinfo`)
        #[arg(long)]
        zoneinfo: Option<PathBuf>,

        /// Output SQLite `tz.db` path (e.g. `data/global/tz.db`)
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Source attribution label stored in `meta`
        #[arg(long, default_value = "timezone-boundary-builder + IANA TZDB")]
        source: String,

        /// Douglas-Peucker polygon simplification tolerance in degrees (0 = full raw precision, default 0.001 ≈ 110m)
        #[arg(long, default_value_t = 0.001)]
        simplify: f64,
    },

    /// Offline sub-millisecond IANA Timezone, UTC/DST offset, and local time lookup for `(lat, lon)`.
    Timezone {
        /// Optional path to geocoding index directory (auto-discovers `<db>/tz.db`)
        #[arg(long)]
        db: Option<PathBuf>,

        /// Explicit path to `tz.db` SQLite file (overrides auto-discovery from `--db`)
        #[arg(long)]
        tz: Option<PathBuf>,

        /// Latitude in decimal degrees
        #[arg(long, allow_hyphen_values = true)]
        lat: f64,

        /// Longitude in decimal degrees
        #[arg(long, allow_hyphen_values = true)]
        lon: f64,

        /// Optional Unix epoch seconds (defaults to current UTC wall-clock time)
        #[arg(long, allow_hyphen_values = true)]
        timestamp: Option<i64>,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },

    /// Apply one or more local OpenStreetMap `.osc` / `.osc.gz` changefiles incrementally into
    /// `<db>/osm_delta.db` (atomic swap triggers zero-downtime hot-reload in running servers).
    ApplyOsc {
        /// Path to SQLite index directory or `core.db` (writes sibling `osm_delta.db` unless `--out` is set)
        #[arg(long)]
        db: PathBuf,

        /// Optional explicit path for `osm_delta.db`
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,

        /// Optional bounding box filter: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        bbox: Option<String>,

        /// Optional replication sequence number to record in delta metadata
        #[arg(long)]
        sequence: Option<u64>,

        /// One or more `.osc` or `.osc.gz` OSM changefiles to apply in order
        files: Vec<PathBuf>,
    },

    /// Live incremental OpenStreetMap replication sync (`minute`, `hour`, `day`, or custom Geofabrik URL).
    /// Streams `.osc.gz` diffs in pure Rust and atomically hot-reloads `<db>/osm_delta.db`.
    SyncOsm {
        /// Path to SQLite index directory or `core.db` (writes sibling `osm_delta.db` unless `--out` is set)
        #[arg(long)]
        db: PathBuf,

        /// Optional explicit path for `osm_delta.db`
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,

        /// Replication stream: `minute`, `hour`, `day`, or custom base URL (e.g. Geofabrik regional updates)
        #[arg(long, default_value = "minute")]
        source: String,

        /// Optional starting sequence number (resumes from stored checkpoint or latest sequence when omitted)
        #[arg(long)]
        sequence: Option<u64>,

        /// Maximum sequential diffs to apply per pass
        #[arg(long, default_value_t = 5)]
        max_steps: usize,

        /// Optional bounding box filter: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        bbox: Option<String>,

        /// Keep running continuously as a background replication daemon
        #[arg(long)]
        watch: bool,

        /// Polling interval in seconds for `--watch` mode (defaults to 60s minute / 600s hour / 3600s day)
        #[arg(long)]
        interval_secs: Option<u64>,
    },

    /// Build a lightweight global `router.db` (v2 RoaringBitmap) across unlimited geographic shards.
    BuildRouter {
        /// Partitioned index directory containing `shards/*/core.db` (writes `<dir>/router.db`)
        #[arg(long)]
        dir: PathBuf,

        /// Optional custom output path for router.db (defaults to `<dir>/router.db`)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },

    /// In-place parallel planet enrichment across all shards: backfill GeoNames city populations
    /// and idempotently inject Wikipedia-notable global landmarks (cathedrals, mosques, temples,
    /// capitols, monuments, ruins).
    EnrichPlanet {
        /// Partitioned index directory containing `shards/*/core.db`
        #[arg(long)]
        dir: PathBuf,

        /// Optional GeoNames TSV of populated cities (`feature_class = 'P'`) for population backfill
        #[arg(long)]
        cities_tsv: Option<PathBuf>,

        /// Optional GeoNames TSV of notable landmarks (`feature_class = 'S'/'L'/'T'/'H'`)
        #[arg(long)]
        landmarks_tsv: Option<PathBuf>,

        /// Optional Overture Places TSV of multilingual landmarks (`names.common` aliases)
        #[arg(long)]
        overture_places_tsv: Option<PathBuf>,

        /// Minimum GeoNames city population to backfill
        #[arg(long, default_value_t = 5000)]
        min_pop: u64,
    },

    /// Extract `addr:housenumber` + `addr:street` rooftop points from an OSM `.osm.pbf` extract
    /// into an OpenAddresses-compatible CSV (`LON,LAT,NUMBER,STREET,CITY,POSTCODE`).
    ExtractOsmAddresses {
        /// Input OSM `.osm.pbf` file (e.g. Geofabrik `great-britain-latest.osm.pbf`)
        #[arg(long)]
        osm: PathBuf,

        /// Output OpenAddresses-format CSV path
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Download pre-built regional/planet SQLite shards or ultra-compact mobile packs from Cloudflare R2 CDN.
    Pull {
        /// Preset (`us_ca`, `us_ny`, `gb`, `us`, `eu`, `apac`, `americas`, `planet`),
        /// comma-separated shard IDs (e.g. `us_ca,gb_lon,jp_kanto`), or with `--mobile`:
        /// comma-separated mobile pack IDs (e.g. `world_base,sf_bay,london` or `all`)
        target: Option<String>,

        /// Output index directory (writes `<out>/shards/<id>/core.db` + `router.db`, or `<out>/<pack>.db` with `--mobile`)
        #[arg(long, short = 'o', default_value = "data/texspace")]
        out: PathBuf,

        /// Download ultra-compact mobile offline packs (`world_base` + city/metro packs) instead of full server shards
        #[arg(long)]
        mobile: bool,

        /// Smart geo-download for `--mobile`: resolve `lat,lon` (e.g. `37.7749,-122.4194`) to the local city/metro pack (+ `world_base`)
        #[arg(long, allow_hyphen_values = true)]
        near: Option<String>,

        /// With `--mobile --near`: prefer the smallest compressed pack covering the coordinate (e.g. `sf_city` 5.2 MB instead of `sf_bay` 27.7 MB)
        #[arg(long)]
        compact_geo: bool,

        /// With `--mobile --near`: skip `world_base.db` when a local metro pack matches (ultra-small single-city footprint)
        #[arg(long)]
        no_world_base: bool,

        /// Preview selected packs and download sizes without downloading
        #[arg(long)]
        dry_run: bool,

        /// Also download Tier-2.5 `buildings.db` rooftop sidecars where available
        #[arg(long)]
        with_buildings: bool,

        /// List available presets/packs and compressed download sizes without downloading
        #[arg(long)]
        list: bool,

        /// Manifest URL (defaults to official Cloudflare R2 mirror for server shards or mobile packs)
        #[arg(long)]
        manifest: Option<String>,

        /// Number of parallel downloads
        #[arg(long, short = 'j', default_value_t = 4)]
        jobs: usize,

        /// Re-download files even if they already exist locally
        #[arg(long)]
        force: bool,
    },

    /// Build ultra-compact offline mobile packs (city/metro bbox packs or global `world_base.db`).
    PackMobile {
        #[command(subcommand)]
        mode: PackMobileMode,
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

    /// Geocode a single freeform or structured text query (supports single DB, partitioned index, & overlays).
    Query {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) mounted on top of the base index (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Query text (e.g. "4865 Mission St, San Francisco, CA 94112")
        text: String,

        /// Max number of results to return
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Ranking profile: balanced, delivery, real_estate, consumer, emergency
        #[arg(long, default_value = "balanced")]
        profile: String,

        /// Show routed shards, AMRs, DFS states explored, and latency breakdown
        #[arg(long)]
        explain: bool,

        /// Output compact token-efficient agent JSON
        #[arg(long)]
        compact: bool,

        /// Output raw JSON SearchResponse
        #[arg(long)]
        json: bool,

        /// Output Pelias-compatible GeoJSON FeatureCollection
        #[arg(long)]
        pelias: bool,

        /// Optional soft focus bias latitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lat: Option<f64>,

        /// Optional soft focus bias longitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lon: Option<f64>,

        /// Optional hard bounding box filter: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        bbox: Option<String>,
    },

    /// Field-level structured geocoding with concordance scoring & conflict reporting.
    Structured {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        #[arg(long)]
        address: Option<String>,
        #[arg(long)]
        housenumber: Option<String>,
        #[arg(long)]
        street: Option<String>,
        #[arg(long)]
        unit: Option<String>,
        #[arg(long)]
        locality: Option<String>,
        #[arg(long)]
        region: Option<String>,
        #[arg(long)]
        postalcode: Option<String>,
        #[arg(long)]
        apn: Option<String>,

        /// Ranking profile: balanced, delivery, real_estate, consumer, emergency
        #[arg(long, default_value = "balanced")]
        profile: String,

        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        #[arg(long)]
        explain: bool,
        #[arg(long)]
        compact: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        pelias: bool,
    },

    /// Relational proximity & directional spatial search (e.g. "hospitals within 2km of SFO").
    Nearby {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Natural-language relational query (e.g. "hospitals within 2km of SFO", "200m north of Market and Castro, SF")
        query: Option<String>,

        /// Place/category filter (e.g. "hospitals", "coffee", "schools", "parks")
        #[arg(long)]
        what: Option<String>,

        /// Textual anchor to resolve (e.g. "SFO", "4865 Mission St, SF")
        #[arg(long)]
        anchor: Option<String>,

        /// Explicit anchor latitude (alternative to --anchor)
        #[arg(long, allow_hyphen_values = true)]
        lat: Option<f64>,

        /// Explicit anchor longitude (alternative to --anchor)
        #[arg(long, allow_hyphen_values = true)]
        lon: Option<f64>,

        /// Search radius in meters
        #[arg(long)]
        radius_m: Option<f64>,

        /// Directional cone filter: north, northeast, east, southeast, south, southwest, west, northwest
        #[arg(long)]
        direction: Option<String>,

        #[arg(long, short = 'n', default_value_t = 10)]
        limit: usize,

        #[arg(long)]
        compact: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        pelias: bool,
    },

    /// Reverse-geocode a coordinate `(lat, lon)` -> Parcel PIP -> Address -> POI/Street -> WOF Hierarchy.
    Reverse {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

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

        /// Output compact token-efficient agent JSON
        #[arg(long)]
        compact: bool,

        /// Output raw JSON ReverseResponse
        #[arg(long)]
        json: bool,

        /// Output Pelias-compatible `/v1/reverse` GeoJSON FeatureCollection
        #[arg(long)]
        pelias: bool,
    },

    /// Sub-2ms typeahead / autocomplete with optional viewport/focus bias.
    Autocomplete {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Partial prefix text (e.g. "4865 Miss", "San Fran", "Golden G")
        text: String,

        /// Max number of suggestions to return
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Output compact agent JSON
        #[arg(long)]
        compact: bool,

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

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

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

    /// Start a Pelias + agent-friendly HTTP geocoding server (/v1/*, /openapi.json, /llms.txt).
    Serve {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Optional path to offline `geoip.db` (auto-discovered next to `router.db`/`core.db` when omitted)
        #[arg(long)]
        geoip: Option<PathBuf>,

        /// Optional path to offline `tz.db` (auto-discovered next to `router.db`/`core.db` when omitted)
        #[arg(long)]
        tz: Option<PathBuf>,

        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        #[arg(long, default_value_t = 4000)]
        port: u16,

        /// Maximum number of queries accepted per POST /v1/batch request (falls back to TEXSPACE_MAX_BATCH_SIZE, default 10000)
        #[arg(long)]
        max_batch_size: Option<usize>,

        /// Maximum concurrent POST /v1/batch requests before returning HTTP 429 (falls back to TEXSPACE_MAX_CONCURRENT_BATCHES, default 4)
        #[arg(long)]
        max_concurrent_batches: Option<usize>,

        /// Cache-Control max-age seconds for idempotent GET endpoints & CDN edge caching (0 = disabled; falls back to TEXSPACE_CACHE_SECONDS, default 300)
        #[arg(long)]
        cache_seconds: Option<u64>,

        /// Optional background live OSM diff replication stream (`minute`, `hour`, `day`, or custom URL)
        #[arg(long)]
        osm_sync: Option<String>,

        /// Polling interval in seconds for `--osm-sync` (defaults to 60s minute / 600s hour / 3600s day)
        #[arg(long)]
        osm_sync_interval: Option<u64>,

        /// Optional bounding box filter for `--osm-sync`: min_lat,min_lon,max_lat,max_lon
        #[arg(long)]
        osm_sync_bbox: Option<String>,
    },

    /// Start a native pure-Rust MCP (Model Context Protocol) JSON-RPC 2.0 server over stdin/stdout.
    Mcp {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Optional path to offline `geoip.db` (auto-discovered next to `router.db`/`core.db` when omitted)
        #[arg(long)]
        geoip: Option<PathBuf>,

        /// Optional path to offline `tz.db` (auto-discovered next to `router.db`/`core.db` when omitted)
        #[arg(long)]
        tz: Option<PathBuf>,
    },

    /// Parallel multi-threaded bulk geocoder for CSV files or NDJSON streams (stdin or --input).
    Batch {
        /// Path to SQLite index, `router.db`, or partitioned index directory
        #[arg(long)]
        db: PathBuf,

        /// Optional private overlay SQLite shard(s) (repeatable)
        #[arg(long)]
        overlay: Vec<PathBuf>,

        /// Optional input file (.csv or .ndjson/.jsonl); reads NDJSON from stdin when omitted
        #[arg(long, short = 'i')]
        input: Option<PathBuf>,

        /// Optional output file; writes to stdout when omitted
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,

        /// CSV column containing query text (auto-detects query/address/full_address/text if omitted)
        #[arg(long)]
        query_col: Option<String>,

        /// Number of parallel worker threads (`0` = all logical CPU cores, `1` = sequential)
        #[arg(long, short = 't', default_value_t = 1)]
        threads: usize,

        /// Max number of results per query
        #[arg(long, short = 'n', default_value_t = 5)]
        limit: usize,

        /// Ranking profile: balanced, delivery, real_estate, consumer, emergency
        #[arg(long, default_value = "balanced")]
        profile: String,

        /// Emit compact agent JSON records instead of full SearchResult objects
        #[arg(long)]
        compact: bool,

        /// Include 20-dimensional GBDT ranking feature vector per candidate (for offline LTR training)
        #[arg(long)]
        dump_features: bool,

        /// Print throughput summary (QPS & addresses/min) to stderr when finished
        #[arg(long)]
        stats: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // Always send tracing diagnostics to stderr so stdout stays pure JSON/CSV/JSON-RPC for MCP & batch pipelines.
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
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
            overture_divisions,
            overture_roads,
            overture_postcodes,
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
            for p in overture_divisions {
                entities.extend(overture::read_overture_divisions_tsv(&p)?);
            }
            for p in overture_roads {
                entities.extend(overture::read_overture_roads_tsv(&p)?);
            }
            for p in overture_postcodes {
                entities.extend(overture::read_overture_postcodes_tsv(&p)?);
            }

            if let Some((min_la, min_lo, max_la, max_lo)) = bbox_filter {
                let in_box = |la: f64, lo: f64| {
                    la >= min_la && la <= max_la && lo >= min_lo && lo <= max_lo
                };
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
            bbox,
            out,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let mut parcel_rows = Vec::new();
            for p in parcel_paths {
                parcel_rows.extend(parcels::read_parcels_path(&p)?);
            }
            if let Some((min_la, min_lo, max_la, max_lo)) = bbox_filter {
                parcel_rows.retain(|p| {
                    p.lat >= min_la && p.lat <= max_la && p.lon >= min_lo && p.lon <= max_lo
                });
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

        Commands::BuildOverlay { input, out } => {
            let mut entities = Vec::new();
            for p in &input {
                entities.extend(overlay::read_overlay_table(p)?);
            }
            if entities.is_empty() {
                bail!("no valid overlay entities parsed from {:?}", input);
            }
            let report = IndexBuilder::new(BuildConfig::default())
                .build(&out, entities, Vec::new(), Vec::new())?;
            println!(
                "\nBuilt private overlay shard {} in {:.2}s ({:.2} KB) — entities={} attributes={}",
                out.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / 1024.0,
                report.entities,
                report.attributes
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
                "\nBuilt router v3 (RoaringBitmap + prominence + admin trigrams) {} in {:.2}s ({:.2} MB)",
                out_path.display(),
                report.elapsed_secs,
                report.db_size_bytes as f64 / (1024.0 * 1024.0)
            );
            println!(
                "  shards={}  distinct_attributes={}  distinct_apns={}  admin_places={}  admin_trigrams={}",
                report.shards,
                report.distinct_attributes,
                report.distinct_apns,
                report.admin_places,
                report.admin_trigrams
            );
        }

        Commands::EnrichPlanet {
            dir,
            cities_tsv,
            landmarks_tsv,
            overture_places_tsv,
            min_pop,
        } => {
            let t0 = Instant::now();
            let cities = match cities_tsv {
                Some(p) => geonames::read_geonames_cities_tsv(&p, min_pop)?,
                None => Vec::new(),
            };
            let mut landmarks = match landmarks_tsv {
                Some(p) => geonames::read_geonames_tsv(&p)?,
                None => Vec::new(),
            };
            if let Some(p) = overture_places_tsv {
                landmarks.extend(overture::read_overture_places_tsv(&p)?);
            }
            let shards_dir = dir.join("shards");
            let mut shard_cores: Vec<(String, PathBuf)> = Vec::new();
            if shards_dir.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
                    .filter_map(|e| e.ok())
                    .collect();
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let sdir = entry.path();
                    let core = sdir.join("core.db");
                    if sdir.is_dir() && core.exists() {
                        shard_cores.push((entry.file_name().to_string_lossy().into_owned(), core));
                    }
                }
            }
            if shard_cores.is_empty() {
                bail!("no shards found under {}", shards_dir.display());
            }
            let results: Vec<(String, Result<texspace_index::ShardEnrichStats>)> = shard_cores
                .par_iter()
                .map(|(name, core)| {
                    (
                        name.clone(),
                        enrich_shard_with_geonames(core, &cities, &landmarks),
                    )
                })
                .collect();

            let mut total_cities = 0usize;
            let mut total_landmarks = 0usize;
            let mut total_new_attrs = 0usize;
            for (name, res) in results {
                let st = res.with_context(|| format!("enriching shard {name}"))?;
                total_cities += st.cities_updated;
                total_landmarks += st.landmarks_added;
                total_new_attrs += st.new_attributes;
            }
            println!(
                "\nEnriched {} shards in {:.2}s — cities_updated={}  landmarks_added={}  new_attributes={}",
                shard_cores.len(),
                t0.elapsed().as_secs_f64(),
                total_cities,
                total_landmarks,
                total_new_attrs
            );
        }

        Commands::ExtractOsmAddresses { osm, out } => {
            let t0 = Instant::now();
            let addresses = osm::read_osm_addresses_only(&osm)?;
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let mut wtr = csv::Writer::from_path(&out)?;
            wtr.write_record(["LON", "LAT", "NUMBER", "STREET", "CITY", "POSTCODE"])?;
            for a in &addresses {
                wtr.write_record([
                    format!("{:.6}", a.lon),
                    format!("{:.6}", a.lat),
                    a.housenumber.clone(),
                    a.street_display.clone(),
                    a.city.clone(),
                    a.postcode.clone(),
                ])?;
            }
            wtr.flush()?;
            println!(
                "Extracted {} OSM rooftop addresses from {} -> {} in {:.2}s",
                addresses.len(),
                osm.display(),
                out.display(),
                t0.elapsed().as_secs_f64()
            );
        }

        Commands::Pull {
            target,
            out,
            mobile,
            near,
            compact_geo,
            no_world_base,
            dry_run,
            with_buildings,
            list,
            manifest,
            jobs,
            force,
        } => {
            if mobile || near.is_some() {
                let target_str = target.as_deref().unwrap_or("world_base,sf_bay");
                let manifest_url = manifest
                    .as_deref()
                    .unwrap_or("https://shards.texspace.dev/mobile/latest.json");
                let near_coord = match near.as_deref() {
                    Some(raw) => Some(parse_lat_lon_arg(raw)?),
                    None => None,
                };
                cmd_pull_mobile(
                    target_str,
                    &out,
                    near_coord,
                    compact_geo,
                    no_world_base,
                    dry_run,
                    list,
                    manifest_url,
                    jobs,
                    force,
                )?;
            } else {
                let target_str = target.as_deref().unwrap_or("us_ca");
                let manifest_url = manifest
                    .as_deref()
                    .unwrap_or("https://shards.texspace.dev/latest.json");
                cmd_pull(target_str, &out, with_buildings, list, manifest_url, jobs, force)?;
            }
        }

        Commands::PackMobile { mode } => match mode {
            PackMobileMode::Metro {
                from,
                id,
                bbox,
                out,
                address_mode,
                max_deviation_m,
                anchor_stride,
            } => {
                let parsed_bbox = parse_bbox_arg(&bbox)?;
                let addr_mode = MobileAddressMode::from_str(&address_mode)?;
                let cfg = MetroPackConfig {
                    pack_id: id,
                    bbox: parsed_bbox,
                    address_mode: addr_mode,
                    compact_max_deviation_m: max_deviation_m,
                    compact_anchor_stride: anchor_stride,
                    ..MetroPackConfig::default()
                };
                let rep = build_metro_pack(&from, &out, &cfg)?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
            PackMobileMode::WorldBase {
                from,
                out,
                min_locality_pop,
                min_landmark_pop,
                include_postcodes,
            } => {
                let cfg = WorldBaseConfig {
                    min_locality_pop,
                    min_landmark_pop,
                    include_postcodes,
                    ..WorldBaseConfig::default()
                };
                let rep = build_world_base_pack(&from, &out, &cfg)?;
                println!("{}", serde_json::to_string_pretty(&rep)?);
            }
        },

        Commands::Audit { db, top, check } => {
            if let Some(router_path) = RouterReader::resolve_router_path(&db) {
                let router = RouterReader::open(&router_path)?;
                println!(
                    "=== Partitioned Index Router ({}, {} shards) ===",
                    router_path.display(),
                    router.shards().len()
                );
                for sd in router.shards() {
                    println!("\n--- Shard [{}] ({}) ---", sd.name, sd.core_path.display());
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
            overlay: overlays,
            text,
            limit,
            profile,
            explain,
            compact,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
            let opts = QueryOptions {
                limit,
                focus_point: focus_lat.zip(focus_lon),
                boundary_rect: parse_bbox(bbox.as_deref())?,
                explain,
                profile: RankingProfile::from_str(&profile)?,
                ..QueryOptions::default()
            };
            let resp = engine.query(&text, &opts)?;
            if compact {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_compact_search_json(&resp))?
                );
            } else if pelias {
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

        Commands::Structured {
            db,
            overlay: overlays,
            address,
            housenumber,
            street,
            unit,
            locality,
            region,
            postalcode,
            apn,
            profile,
            limit,
            explain,
            compact,
            json,
            pelias,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
            let req = StructuredQuery {
                address,
                housenumber,
                street,
                unit,
                locality,
                region,
                postalcode,
                apn,
                profile: RankingProfile::from_str(&profile)?,
                limit,
                explain,
                ..StructuredQuery::default()
            };
            let resp = engine.structured(&req)?;
            if compact {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_compact_structured_json(&resp))?
                );
            } else if pelias {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_pelias_structured_geojson(&resp))?
                );
            } else if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!(
                    "Structured: \"{}\" ({:.2} ms | field_conflicts={:?})",
                    resp.canonical_query, resp.timings.total_ms, resp.field_conflicts
                );
                for (i, r) in resp.results.iter().enumerate() {
                    println!(
                        "  {}. {} [{}/{} | level={}] ({:.5}, {:.5}) score={:.2} conf={:.2}",
                        i + 1,
                        r.label,
                        r.source.as_str(),
                        r.layer.as_str(),
                        r.match_level,
                        r.lat,
                        r.lon,
                        r.score,
                        r.confidence
                    );
                }
            }
        }

        Commands::Nearby {
            db,
            overlay: overlays,
            query,
            what,
            anchor,
            lat,
            lon,
            radius_m,
            direction,
            limit,
            compact,
            json,
            pelias,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
            let mut req = if let Some(raw_q) = query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                parse_relational_query(raw_q).with_context(|| {
                    format!("could not parse relational query '{raw_q}' (e.g. 'hospitals within 2km of SFO' or '200m north of Market and Castro, SF')")
                })?
            } else {
                NearbyQuery::default()
            };
            if let Some(w) = what {
                req.what = Some(w);
            }
            if let Some(a) = anchor {
                req.anchor_query = Some(a);
            }
            if let Some(pt) = lat.zip(lon) {
                req.anchor_point = Some(pt);
            }
            if let Some(r) = radius_m {
                req.radius_m = r;
            }
            if let Some(d) = direction {
                req.direction = Some(CardinalDirection::from_str(&d)?);
            }
            req.limit = limit;

            let resp = engine.nearby(&req)?;
            if compact {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_compact_nearby_json(&resp))?
                );
            } else if pelias {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_pelias_nearby_geojson(&resp))?
                );
            } else if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                if let Some(anc) = &resp.anchor {
                    println!(
                        "Nearby what={:?} anchor=\"{}\" ({:.5}, {:.5}) r={:.0}m dir={:?} [{:.2} ms]",
                        resp.what, anc.label, anc.lat, anc.lon, resp.radius_m, resp.direction, resp.total_ms
                    );
                } else {
                    println!("Nearby: anchor not found ({:.2} ms)", resp.total_ms);
                }
                for (i, r) in resp.results.iter().enumerate() {
                    println!(
                        "  {}. {} [{}/{} | {}]  ({:.5}, {:.5})  dist={:.0}m ({})",
                        i + 1,
                        r.label,
                        r.source.as_str(),
                        r.layer.as_str(),
                        r.match_level,
                        r.lat,
                        r.lon,
                        r.distance_m,
                        r.compass
                    );
                }
            }
        }

        Commands::Reverse {
            db,
            overlay: overlays,
            lat,
            lon,
            limit,
            radius_m,
            compact,
            json,
            pelias,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
            let opts = ReverseOptions {
                limit,
                max_radius_m: radius_m,
            };
            let resp = engine.reverse(lat, lon, &opts)?;
            if compact {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_compact_reverse_json(&resp))?
                );
            } else if pelias {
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
            overlay: overlays,
            text,
            limit,
            compact,
            json,
            pelias,
            focus_lat,
            focus_lon,
            bbox,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
            let opts = QueryOptions {
                limit,
                focus_point: focus_lat.zip(focus_lon),
                boundary_rect: parse_bbox(bbox.as_deref())?,
                ..QueryOptions::default()
            };
            let resp = engine.autocomplete(&text, &opts)?;
            if compact {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&to_compact_search_json(&resp))?
                );
            } else if pelias {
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

        Commands::Repl {
            db,
            overlay: overlays,
            limit,
            explain,
        } => {
            let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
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

        Commands::BuildGeoip {
            city_csv,
            asn_tsv,
            out,
            source,
        } => {
            let t0 = Instant::now();
            let meta =
                GeoIpBuilder::build_from_files(&city_csv, asn_tsv.as_deref(), &out, &source)?;
            println!(
                "Built {} in {:.2}s (source: {}, ipv4: {}, ipv6: {}, asn: {}, unique locations: {})",
                meta.path.display(),
                t0.elapsed().as_secs_f64(),
                meta.source,
                meta.ipv4_ranges,
                meta.ipv6_ranges,
                meta.asn_ranges,
                meta.locations
            );
        }

        Commands::Geoip {
            db,
            geoip,
            mut ips,
            json: as_json,
        } => {
            if ips.is_empty() {
                let stdin = io::stdin();
                for line in stdin.lock().lines() {
                    let l = line?;
                    let t = l.trim();
                    if !t.is_empty() {
                        ips.push(t.to_string());
                    }
                }
            }
            if ips.is_empty() {
                bail!("provide at least one IP address as an argument or via stdin");
            }
            let engine_opt = match (&db, &geoip) {
                (Some(db_path), Some(gp)) => {
                    let mut e = TexspaceEngine::open(db_path)?;
                    e.attach_geoip(gp)?;
                    Some(e)
                }
                (Some(db_path), None) => Some(TexspaceEngine::open(db_path)?),
                (None, _) => None,
            };
            let standalone_reader = if engine_opt.is_none() {
                let gp = geoip.ok_or_else(|| {
                    anyhow::anyhow!("pass --geoip <path/to/geoip.db> or --db <index_dir>")
                })?;
                Some(GeoIpReader::open(&gp)?)
            } else {
                None
            };

            let single = ips.len() == 1;
            for ip in &ips {
                let res = if let Some(ref eng) = engine_opt {
                    eng.geoip(ip)?
                } else {
                    standalone_reader.as_ref().unwrap().lookup(ip)?
                };
                if as_json {
                    if single {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    } else {
                        println!("{}", serde_json::to_string(&res)?);
                    }
                } else if res.is_private {
                    println!(
                        "{}  [IPv{} | {}]  (private/special-use, {:.3} ms)",
                        res.ip, res.ip_version, res.network_type, res.total_ms
                    );
                } else if res.found {
                    let lbl = res.label.as_deref().unwrap_or("unknown");
                    let coord = match (res.lat, res.lon) {
                        (Some(la), Some(lo)) => format!("({la:.4}, {lo:.4})"),
                        _ => "(no coords)".to_string(),
                    };
                    let asn_str = match (res.asn, res.org.as_deref()) {
                        (Some(a), Some(o)) => format!("  AS{a} {o}"),
                        (Some(a), None) => format!("  AS{a}"),
                        _ => String::new(),
                    };
                    println!(
                        "{}  {}  {}{asn_str}  [{:.3} ms]",
                        res.ip, lbl, coord, res.total_ms
                    );
                } else {
                    println!("{}  (not found, {:.3} ms)", res.ip, res.total_ms);
                }
            }
        }

        Commands::BuildTz {
            tsv,
            zoneinfo,
            out,
            source,
            simplify,
        } => {
            let t0 = Instant::now();
            let meta = TimezoneBuilder::build_from_tsv_with_simplify(
                &tsv,
                zoneinfo.as_deref(),
                &out,
                &source,
                simplify,
            )?;
            println!(
                "Built {} in {:.2}s ({:.2} MB | source: {} | zones: {} | polygons: {} | tzif_rules: {})",
                meta.path.display(),
                t0.elapsed().as_secs_f64(),
                meta.db_size_bytes as f64 / (1024.0 * 1024.0),
                meta.source,
                meta.zones,
                meta.polygons,
                meta.tzif_rules
            );
        }

        Commands::Timezone {
            db,
            tz,
            lat,
            lon,
            timestamp,
            json: as_json,
        } => {
            let res = match (&db, &tz) {
                (Some(db_path), Some(tp)) => {
                    let mut e = TexspaceEngine::open(db_path)?;
                    e.attach_timezone(tp)?;
                    e.timezone(lat, lon, timestamp)?
                }
                (Some(db_path), None) => {
                    let e = TexspaceEngine::open(db_path)?;
                    e.timezone(lat, lon, timestamp)?
                }
                (None, Some(tp)) => {
                    let r = TimezoneReader::open(tp)?;
                    r.lookup(lat, lon, timestamp)?
                }
                (None, None) => {
                    bail!("pass --tz <path/to/tz.db> or --db <index_dir>")
                }
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                let dst_lbl = if res.is_dst { "DST" } else { "STD" };
                println!(
                    "{} ({}, UTC{}, {})  local={}  [{:.3} ms]",
                    res.tzid,
                    res.abbreviation,
                    res.utc_offset,
                    dst_lbl,
                    res.local_time,
                    res.total_ms
                );
            }
        }

        Commands::ApplyOsc {
            db,
            out,
            bbox,
            sequence,
            files,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let delta_path = osm_sync::resolve_delta_path(&db, out.as_deref());
            let meta = osm_sync::apply_local_osc_files(&delta_path, &files, bbox_filter, sequence)?;
            println!(
                "Applied {} diff(s) -> {} (seq={:?}, entities={}, addresses={}, tombstones={})",
                files.len(),
                meta.path.display(),
                meta.sequence,
                meta.entities,
                meta.addresses,
                meta.tombstones
            );
        }

        Commands::SyncOsm {
            db,
            out,
            source,
            sequence,
            max_steps,
            bbox,
            watch,
            interval_secs,
        } => {
            let bbox_filter = parse_bbox(bbox.as_deref())?;
            let delta_path = osm_sync::resolve_delta_path(&db, out.as_deref());
            let interval =
                interval_secs.unwrap_or_else(|| osm_sync::default_sync_interval_secs(&source));
            let mut next_explicit = sequence;
            loop {
                let (applied, meta) = osm_sync::sync_osm_once(
                    &delta_path,
                    &source,
                    next_explicit,
                    max_steps,
                    bbox_filter,
                )?;
                next_explicit = None;
                println!(
                    "OSM sync ({}): applied={} seq={:?} ts={} delta_entities={} delta_addresses={} tombstones={} -> {}",
                    source,
                    applied,
                    meta.sequence,
                    meta.timestamp.as_deref().unwrap_or("-"),
                    meta.entities,
                    meta.addresses,
                    meta.tombstones,
                    delta_path.display()
                );
                if !watch {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_secs(interval.max(15))).await;
            }
        }

        Commands::Serve {
            db,
            overlay: overlays,
            geoip,
            tz,
            host,
            port,
            max_batch_size,
            max_concurrent_batches,
            cache_seconds,
            osm_sync,
            osm_sync_interval,
            osm_sync_bbox,
        } => {
            let max_batch_size = max_batch_size
                .or_else(|| std::env::var("TEXSPACE_MAX_BATCH_SIZE").ok()?.parse().ok())
                .unwrap_or(10_000);
            let max_concurrent_batches = max_concurrent_batches
                .or_else(|| {
                    std::env::var("TEXSPACE_MAX_CONCURRENT_BATCHES")
                        .ok()?
                        .parse()
                        .ok()
                })
                .unwrap_or(4);
            let cache_seconds = cache_seconds
                .or_else(|| std::env::var("TEXSPACE_CACHE_SECONDS").ok()?.parse().ok())
                .unwrap_or(300);
            let osm_sync_src = osm_sync.or_else(|| {
                std::env::var("TEXSPACE_OSM_SYNC")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            if let Some(src) = osm_sync_src {
                let delta_path = osm_sync::resolve_delta_path(&db, None);
                let interval = osm_sync_interval
                    .unwrap_or_else(|| osm_sync::default_sync_interval_secs(&src));
                let bbox_filter = parse_bbox(osm_sync_bbox.as_deref())?;
                osm_sync::spawn_background_osm_sync(delta_path, src, interval, bbox_filter);
            }
            serve::run_server(
                db,
                overlays,
                geoip,
                tz,
                &host,
                port,
                serve::ServerConfig {
                    max_batch_size,
                    max_concurrent_batches,
                    cache_seconds,
                },
            )
            .await?;
        }

        Commands::Mcp {
            db,
            overlay: overlays,
            geoip,
            tz,
        } => {
            mcp::run_mcp_server(db, overlays, geoip, tz)?;
        }

        Commands::Batch {
            db,
            overlay: overlays,
            input,
            output,
            query_col,
            threads,
            limit,
            profile,
            compact,
            dump_features,
            stats,
        } => {
            run_batch(
                db,
                overlays,
                input,
                output,
                query_col,
                threads,
                limit,
                RankingProfile::from_str(&profile)?,
                compact,
                dump_features,
                stats,
            )?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_batch(
    db: PathBuf,
    overlays: Vec<PathBuf>,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    query_col: Option<String>,
    threads: usize,
    limit: usize,
    profile: RankingProfile,
    compact: bool,
    dump_features: bool,
    stats: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let engine = TexspaceEngine::open_with_overlays(&db, &overlays)?;
    let opts = QueryOptions {
        limit,
        profile,
        include_features: dump_features,
        ..QueryOptions::default()
    };

    let pool = if threads != 1 {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if threads > 0 {
            builder = builder.num_threads(threads);
        }
        Some(builder.build()?)
    } else {
        None
    };

    let is_csv = input.as_ref().is_some_and(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
    });

    if is_csv {
        let in_path = input.unwrap();
        let mut rdr = csv::Reader::from_path(&in_path)
            .with_context(|| format!("opening batch CSV {}", in_path.display()))?;
        let headers = rdr.headers()?.clone();
        let q_col_idx = match query_col {
            Some(ref cname) => headers
                .iter()
                .position(|h| h.eq_ignore_ascii_case(cname))
                .with_context(|| format!("column '{cname}' not found in {}", in_path.display()))?,
            None => headers
                .iter()
                .position(|h| {
                    matches!(
                        h.trim().to_ascii_lowercase().as_str(),
                        "query" | "address" | "full_address" | "text" | "location"
                    )
                })
                .unwrap_or(0),
        };
        let rows: Vec<csv::StringRecord> = rdr.records().collect::<std::result::Result<_, _>>()?;
        let n = rows.len();

        let geocode_row = |rec: &csv::StringRecord| -> Vec<String> {
            let q = rec.get(q_col_idx).unwrap_or("");
            let mut out_row: Vec<String> = rec.iter().map(String::from).collect();
            match engine.query(q, &opts) {
                Ok(resp) => {
                    if let Some(top) = resp.results.first() {
                        out_row.push(format!("{:.6}", top.lat));
                        out_row.push(format!("{:.6}", top.lon));
                        out_row.push(top.label.clone());
                        out_row.push(top.layer.as_str().to_string());
                        out_row.push(top.match_level.clone());
                        out_row.push(format!("{:.3}", top.confidence));
                        out_row.push(top.apn.clone().unwrap_or_default());
                    } else {
                        out_row.extend(std::iter::repeat_n(String::new(), 7));
                    }
                }
                Err(_) => {
                    out_row.extend(std::iter::repeat_n(String::new(), 7));
                }
            }
            out_row
        };

        let out_rows: Vec<Vec<String>> = match &pool {
            Some(tp) => tp.install(|| rows.par_iter().map(geocode_row).collect()),
            None => rows.iter().map(geocode_row).collect(),
        };

        let mut writer: Box<dyn Write> = match output {
            Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
            None => Box::new(BufWriter::new(io::stdout().lock())),
        };
        let mut wtr = csv::Writer::from_writer(&mut writer);
        let mut out_headers: Vec<String> = headers.iter().map(String::from).collect();
        out_headers.extend([
            "texspace_lat".to_string(),
            "texspace_lon".to_string(),
            "texspace_label".to_string(),
            "texspace_layer".to_string(),
            "texspace_match_level".to_string(),
            "texspace_confidence".to_string(),
            "texspace_apn".to_string(),
        ]);
        wtr.write_record(&out_headers)?;
        for r in out_rows {
            wtr.write_record(&r)?;
        }
        wtr.flush()?;
        drop(wtr);
        writer.flush()?;

        if stats {
            let secs = t0.elapsed().as_secs_f64().max(1e-6);
            let qps = n as f64 / secs;
            eprintln!(
                "[batch CSV] geocoded {n} rows in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
                qps * 60.0
            );
        }
        return Ok(());
    }

    // NDJSON mode (stdin or --input file), preserving input ordering across parallel chunks!
    let mut lines_in: Vec<(String, String)> = Vec::new();
    let reader: Box<dyn BufRead> = match input {
        Some(ref p) => Box::new(BufReader::new(
            File::open(p).with_context(|| format!("opening batch input {}", p.display()))?,
        )),
        None => Box::new(BufReader::new(io::stdin().lock())),
    };
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: serde_json::Value = serde_json::from_str(trimmed)?;
        let id = req
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let query = req
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        lines_in.push((id, query));
    }

    let n = lines_in.len();
    let eval_item = |(id, query): &(String, String)| -> Result<serde_json::Value> {
        let resp = engine.query(query, &opts)?;
        if compact {
            let mut val = to_compact_search_json(&resp);
            if !id.is_empty() {
                val["id"] = serde_json::json!(id);
            }
            Ok(val)
        } else {
            Ok(serde_json::json!({
                "id": id,
                "query": query,
                "total_ms": resp.timings.total_ms,
                "dfs_ms": resp.timings.texspace_dfs_ms,
                "results": resp.results,
            }))
        }
    };

    let out_vals: Vec<Result<serde_json::Value>> = match &pool {
        Some(tp) => tp.install(|| lines_in.par_iter().map(eval_item).collect()),
        None => lines_in.iter().map(eval_item).collect(),
    };

    let mut out_w: Box<dyn Write> = match output {
        Some(ref p) => Box::new(BufWriter::new(File::create(p)?)),
        None => Box::new(BufWriter::new(io::stdout().lock())),
    };
    for item in out_vals {
        let v = item?;
        serde_json::to_writer(&mut out_w, &v)?;
        writeln!(out_w)?;
    }
    out_w.flush()?;

    if stats {
        let secs = t0.elapsed().as_secs_f64().max(1e-6);
        let qps = n as f64 / secs;
        eprintln!(
            "[batch NDJSON] geocoded {n} queries in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
            qps * 60.0
        );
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
        let conflict_tag = if !r.conflicting_tokens.is_empty() {
            format!(" conflicts={:?}", r.conflicting_tokens)
        } else {
            String::new()
        };
        println!(
            "  {}. {} [{}/{}: {}{}{}]  ({:.5}, {:.5})  score={:.2} conf={:.2}  matched={:?}{}",
            i + 1,
            r.label,
            r.source.as_str(),
            r.layer.as_str(),
            r.match_level,
            apn_tag,
            poly_tag,
            r.lat,
            r.lon,
            r.score,
            r.confidence,
            r.matched_attributes,
            conflict_tag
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

#[derive(serde::Deserialize)]
struct PullArtifact {
    path: String,
    raw_bytes: u64,
    compressed_bytes: u64,
    sha256: String,
}

#[derive(serde::Deserialize)]
struct PullShardEntry {
    core: PullArtifact,
    buildings: Option<PullArtifact>,
}

#[derive(serde::Deserialize)]
struct PullManifest {
    release: String,
    mirrors: Vec<String>,
    presets: std::collections::BTreeMap<String, Vec<String>>,
    router: Option<PullArtifact>,
    shards: std::collections::BTreeMap<String, PullShardEntry>,
}

fn cmd_pull(
    target: &str,
    out_dir: &std::path::Path,
    with_buildings: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let manifest_out = std::process::Command::new("curl")
        .args(["-fsSL", manifest_url])
        .output()
        .context("failed to run `curl` (install curl to use `texspace pull`)")?;
    anyhow::ensure!(
        manifest_out.status.success(),
        "failed to fetch manifest {}: {}",
        manifest_url,
        String::from_utf8_lossy(&manifest_out.stderr).trim()
    );
    let manifest: PullManifest =
        serde_json::from_slice(&manifest_out.stdout).context("parsing remote manifest.json")?;
    let base_url = manifest
        .mirrors
        .first()
        .map(|m| m.trim_end_matches('/').to_string())
        .unwrap_or_else(|| {
            manifest_url
                .rsplit_once('/')
                .map(|(prefix, _)| format!("{prefix}/{}", manifest.release))
                .unwrap_or_else(|| manifest_url.to_string())
        });

    if list_only {
        println!(
            "texspace release {} ({} shards available)\nMirror: {}\n",
            manifest.release,
            manifest.shards.len(),
            base_url
        );
        println!("{:<12} {:>6} {:>12} {:>14}", "Preset", "Shards", "Core (zstd)", "+Buildings");
        println!("{}", "-".repeat(48));
        for (name, sids) in &manifest.presets {
            let core_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .map(|e| e.core.compressed_bytes)
                .sum();
            let bldg_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .filter_map(|e| e.buildings.as_ref())
                .map(|b| b.compressed_bytes)
                .sum();
            let router_add = if name == "planet" {
                manifest.router.as_ref().map(|r| r.compressed_bytes).unwrap_or(0)
            } else {
                0
            };
            println!(
                "{:<12} {:>6} {:>9.2} GB {:>11.2} GB",
                name,
                sids.len(),
                (core_zst + router_add) as f64 / 1e9,
                (core_zst + bldg_zst + router_add) as f64 / 1e9
            );
        }
        return Ok(());
    }

    // Resolve presets + explicit shard IDs
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for piece in target.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if let Some(preset) = manifest.presets.get(piece) {
            for sid in preset {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        } else if manifest.shards.contains_key(piece) {
            if seen.insert(piece.to_string()) {
                selected.push(piece.to_string());
            }
        } else {
            bail!(
                "unknown preset or shard `{piece}` — run `texspace pull --list` to inspect available targets"
            );
        }
    }
    anyhow::ensure!(!selected.is_empty(), "no shards selected");

    // Verify zstd is installed before downloading
    let zstd_ok = std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        zstd_ok,
        "`zstd` binary not found in PATH (install via `brew install zstd` or `apt install zstd`)"
    );

    let full_planet = selected.len() == manifest.shards.len() && manifest.router.is_some();
    let mut downloads: Vec<(String, PathBuf, &PullArtifact)> = Vec::new();
    if full_planet {
        if let Some(router_art) = manifest.router.as_ref() {
            downloads.push((
                "router.db".to_string(),
                out_dir.join("router.db"),
                router_art,
            ));
        }
    }
    for sid in &selected {
        let entry = &manifest.shards[sid];
        downloads.push((
            format!("{sid}/core.db"),
            out_dir.join("shards").join(sid).join("core.db"),
            &entry.core,
        ));
        if with_buildings {
            if let Some(bldg) = entry.buildings.as_ref() {
                downloads.push((
                    format!("{sid}/buildings.db"),
                    out_dir.join("shards").join(sid).join("buildings.db"),
                    bldg,
                ));
            }
        }
    }

    let total_zst: u64 = downloads.iter().map(|(_, _, a)| a.compressed_bytes).sum();
    let total_raw: u64 = downloads.iter().map(|(_, _, a)| a.raw_bytes).sum();
    println!(
        "Pulling texspace {} ({} shards, {} files: {:.2} GB download -> {:.2} GB on disk) -> {}",
        manifest.release,
        selected.len(),
        downloads.len(),
        total_zst as f64 / 1e9,
        total_raw as f64 / 1e9,
        out_dir.display()
    );

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        downloads
            .par_iter()
            .map(|(label, dest, art)| {
                if !force && dest.exists() && dest.metadata().map(|m| m.len()).unwrap_or(0) == art.raw_bytes {
                    println!("  [cached] {label}");
                    return Ok(());
                }
                if let Some(p) = dest.parent() {
                    std::fs::create_dir_all(p)?;
                }
                let url = format!("{base_url}/{}", art.path);
                let tmp_zst = dest.with_extension("db.zst.part");
                let tmp_db = dest.with_extension("db.part");
                let st = std::process::Command::new("curl")
                    .args(["-fsSL", "--retry", "3", "-o"])
                    .arg(&tmp_zst)
                    .arg(&url)
                    .status()
                    .with_context(|| format!("downloading {url}"))?;
                anyhow::ensure!(st.success(), "curl failed for {url}");

                verify_sha256(&tmp_zst, &art.sha256)?;

                let st_dec = std::process::Command::new("zstd")
                    .args(["-d", "-f", "-q"])
                    .arg(&tmp_zst)
                    .arg("-o")
                    .arg(&tmp_db)
                    .status()
                    .context("running zstd decompress")?;
                let _ = std::fs::remove_file(&tmp_zst);
                anyhow::ensure!(st_dec.success(), "zstd decompression failed for {label}");
                std::fs::rename(&tmp_db, dest)?;
                println!(
                    "  [ok] {:<28} ({:.1} MB -> {:.1} MB)",
                    label,
                    art.compressed_bytes as f64 / 1e6,
                    art.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    // For regional pulls, build a compact local router.db across all locally downloaded shards.
    if !full_planet {
        let shards_dir = out_dir.join("shards");
        let mut inputs = Vec::new();
        if shards_dir.is_dir() {
            let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
                .filter_map(|e| e.ok())
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let sdir = entry.path();
                let core = sdir.join("core.db");
                if sdir.is_dir() && core.exists() {
                    let parcels_db = sdir.join("parcels.db");
                    inputs.push(ShardInput {
                        name: entry.file_name().to_string_lossy().into_owned(),
                        core_path: core,
                        parcels_path: parcels_db.exists().then_some(parcels_db),
                    });
                }
            }
        }
        let router_out = out_dir.join("router.db");
        let rep = build_router_db(&inputs, &router_out)?;
        println!(
            "Built local router.db ({:.1} MB, {} shards) in {:.2}s",
            rep.db_size_bytes as f64 / (1024.0 * 1024.0),
            rep.shards,
            rep.elapsed_secs
        );
    }

    println!(
        "\nReady in {:.1}s! Try:\n  texspace query --db {} \"4865 Mission St, San Francisco, CA 94112\"",
        t0.elapsed().as_secs_f64(),
        out_dir.display()
    );
    Ok(())
}

#[derive(Clone, serde::Deserialize)]
struct MobilePackEntry {
    id: String,
    name: String,
    kind: String,
    path: String,
    entities: u64,
    addresses: u64,
    raw_bytes: u64,
    compressed_bytes: u64,
    sha256: String,
    #[serde(default)]
    bbox: Vec<f64>,
}

impl MobilePackEntry {
    fn is_world_base(&self) -> bool {
        self.kind == "mobile_world_base" || self.id == "world_base"
    }

    fn contains(&self, lat: f64, lon: f64) -> bool {
        self.bbox.len() == 4
            && lat >= self.bbox[0]
            && lat <= self.bbox[2]
            && lon >= self.bbox[1]
            && lon <= self.bbox[3]
    }

    fn bbox_area_deg2(&self) -> f64 {
        if self.bbox.len() != 4 {
            return f64::INFINITY;
        }
        (self.bbox[2] - self.bbox[0]).max(0.0) * (self.bbox[3] - self.bbox[1]).max(0.0)
    }

    fn distance_km(&self, lat: f64, lon: f64) -> f64 {
        if self.bbox.len() != 4 {
            return f64::INFINITY;
        }
        if self.contains(lat, lon) {
            return 0.0;
        }
        let clat = lat.clamp(self.bbox[0], self.bbox[2]);
        let clon = lon.clamp(self.bbox[1], self.bbox[3]);
        texspace_spatial::haversine_meters(lat, lon, clat, clon) / 1000.0
    }
}

#[derive(serde::Deserialize)]
struct MobileManifest {
    release: String,
    base_url: String,
    packs: Vec<MobilePackEntry>,
}

fn parse_lat_lon_arg(raw: &str) -> Result<(f64, f64)> {
    let parts: Vec<f64> = raw
        .split(',')
        .map(|s| s.trim().parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("invalid --near coordinate `{raw}`: expected `lat,lon`"))?;
    anyhow::ensure!(
        parts.len() == 2 && (-90.0..=90.0).contains(&parts[0]) && (-180.0..=180.0).contains(&parts[1]),
        "invalid --near coordinate `{raw}`: expected valid WGS84 `lat,lon`"
    );
    Ok((parts[0], parts[1]))
}

struct SmartMobileSelection<'a> {
    selected: Vec<&'a MobilePackEntry>,
    matched_metro: Option<&'a MobilePackEntry>,
    nearest_metro: Option<(&'a MobilePackEntry, f64)>,
}

fn select_smart_mobile_packs<'a>(
    packs: &'a [MobilePackEntry],
    lat: f64,
    lon: f64,
    compact_geo: bool,
    include_world_base: bool,
    border_margin_km: f64,
) -> SmartMobileSelection<'a> {
    let metros: Vec<&MobilePackEntry> = packs.iter().filter(|p| !p.is_world_base()).collect();
    let world_base = packs.iter().find(|p| p.is_world_base());

    let containing: Vec<&MobilePackEntry> = metros
        .iter()
        .copied()
        .filter(|p| p.contains(lat, lon))
        .collect();

    let (matched_metro, nearest_metro) = if !containing.is_empty() {
        let best = if compact_geo {
            containing
                .into_iter()
                .min_by_key(|p| p.compressed_bytes)
        } else {
            containing.into_iter().max_by(|a, b| {
                a.bbox_area_deg2()
                    .partial_cmp(&b.bbox_area_deg2())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        };
        (best, best.map(|b| (b, 0.0)))
    } else {
        let closest = metros
            .into_iter()
            .map(|p| (p, p.distance_km(lat, lon)))
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let matched = closest.and_then(|(p, d)| (d <= border_margin_km).then_some(p));
        (matched, closest)
    };

    let mut selected = Vec::new();
    if let Some(m) = matched_metro {
        selected.push(m);
    }
    if (include_world_base || matched_metro.is_none()) && world_base.is_some() {
        selected.push(world_base.unwrap());
    }

    SmartMobileSelection {
        selected,
        matched_metro,
        nearest_metro,
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_pull_mobile(
    target: &str,
    out_dir: &std::path::Path,
    near: Option<(f64, f64)>,
    compact_geo: bool,
    no_world_base: bool,
    dry_run: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let manifest_out = std::process::Command::new("curl")
        .args(["-fsSL", manifest_url])
        .output()
        .context("failed to run `curl` (install curl to use `texspace pull --mobile`)")?;
    anyhow::ensure!(
        manifest_out.status.success(),
        "failed to fetch mobile manifest {}: {}",
        manifest_url,
        String::from_utf8_lossy(&manifest_out.stderr).trim()
    );
    let manifest: MobileManifest = serde_json::from_slice(&manifest_out.stdout)
        .context("parsing remote mobile manifest.json")?;
    let base_url = manifest.base_url.trim_end_matches('/');

    if list_only {
        println!(
            "texspace mobile packs release {} ({} packs available)\nCatalog: {}\n",
            manifest.release,
            manifest.packs.len(),
            base_url
        );
        println!(
            "{:<14} {:>9} {:>9} {:>10} {:>10}  {}",
            "Pack ID", "zstd MB", "Raw MB", "Entities", "Rooftops", "Region"
        );
        println!("{}", "-".repeat(86));
        for p in &manifest.packs {
            println!(
                "{:<14} {:>9.1} {:>9.1} {:>10} {:>10}  {}",
                p.id,
                p.compressed_bytes as f64 / 1e6,
                p.raw_bytes as f64 / 1e6,
                p.entities,
                p.addresses,
                p.name
            );
        }
        return Ok(());
    }

    let selected: Vec<&MobilePackEntry> = if let Some((lat, lon)) = near {
        let plan = select_smart_mobile_packs(
            &manifest.packs,
            lat,
            lon,
            compact_geo,
            !no_world_base,
            25.0,
        );
        match plan.matched_metro {
            Some(m) => {
                println!(
                    "Smart geo match for ({:.4}, {:.4}): {} (`{}`, {:.1} MB zstd, strategy={})",
                    lat,
                    lon,
                    m.name,
                    m.id,
                    m.compressed_bytes as f64 / 1e6,
                    if compact_geo { "compact" } else { "metro" }
                );
            }
            None => {
                if let Some((nearest, dist_km)) = plan.nearest_metro {
                    println!(
                        "No pre-built metro pack covers ({:.4}, {:.4}) [nearest: `{}` at {:.0} km]. Falling back to `world_base`.",
                        lat, lon, nearest.id, dist_km
                    );
                } else {
                    println!(
                        "No pre-built metro pack covers ({:.4}, {:.4}). Falling back to `world_base`.",
                        lat, lon
                    );
                }
                println!(
                    "Tip: cut a custom rooftop pack for this area anytime with:\n  texspace pack-mobile metro --from data/global --id custom --bbox={:.3},{:.3},{:.3},{:.3} -o custom.db",
                    lat - 0.30,
                    lon - 0.35,
                    lat + 0.30,
                    lon + 0.35
                );
            }
        }
        plan.selected
    } else {
        let by_id: std::collections::HashMap<&str, &MobilePackEntry> =
            manifest.packs.iter().map(|p| (p.id.as_str(), p)).collect();
        let mut out: Vec<&MobilePackEntry> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for piece in target.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if piece.eq_ignore_ascii_case("all") {
                for p in &manifest.packs {
                    if seen.insert(p.id.as_str()) {
                        out.push(p);
                    }
                }
            } else if let Some(&p) = by_id.get(piece) {
                if seen.insert(p.id.as_str()) {
                    out.push(p);
                }
            } else {
                bail!(
                    "unknown mobile pack `{piece}` — run `texspace pull --mobile --list` to inspect available packs"
                );
            }
        }
        out
    };
    anyhow::ensure!(!selected.is_empty(), "no mobile packs selected");

    if dry_run {
        let total_zst: u64 = selected.iter().map(|p| p.compressed_bytes).sum();
        let total_raw: u64 = selected.iter().map(|p| p.raw_bytes).sum();
        println!(
            "Dry run [{}] ({} pack(s), {:.1} MB download -> {:.1} MB on disk):",
            manifest.release,
            selected.len(),
            total_zst as f64 / 1e6,
            total_raw as f64 / 1e6
        );
        for p in &selected {
            println!(
                "  - {:<14} {:>5.1} MB zst -> {:>5.1} MB raw  ({})",
                p.id,
                p.compressed_bytes as f64 / 1e6,
                p.raw_bytes as f64 / 1e6,
                p.name
            );
        }
        return Ok(());
    }

    let zstd_ok = std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        zstd_ok,
        "`zstd` binary not found in PATH (install via `brew install zstd` or `apt install zstd`)"
    );

    let total_zst: u64 = selected.iter().map(|p| p.compressed_bytes).sum();
    let total_raw: u64 = selected.iter().map(|p| p.raw_bytes).sum();
    println!(
        "Pulling {} texspace mobile pack(s) [{}] ({:.1} MB download -> {:.1} MB on disk) -> {}",
        selected.len(),
        manifest.release,
        total_zst as f64 / 1e6,
        total_raw as f64 / 1e6,
        out_dir.display()
    );
    std::fs::create_dir_all(out_dir)?;

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        selected
            .par_iter()
            .map(|p| {
                let dest = out_dir.join(format!("{}.db", p.id));
                if !force
                    && dest.exists()
                    && dest.metadata().map(|m| m.len()).unwrap_or(0) == p.raw_bytes
                {
                    println!("  [cached] {}.db ({})", p.id, p.kind);
                    return Ok(());
                }
                let url = format!("{base_url}/{}", p.path);
                let tmp_zst = dest.with_extension("db.zst.part");
                let tmp_db = dest.with_extension("db.part");
                let st = std::process::Command::new("curl")
                    .args(["-fsSL", "--retry", "3", "-o"])
                    .arg(&tmp_zst)
                    .arg(&url)
                    .status()
                    .with_context(|| format!("downloading {url}"))?;
                anyhow::ensure!(st.success(), "curl failed for {url}");

                verify_sha256(&tmp_zst, &p.sha256)?;

                let st_dec = std::process::Command::new("zstd")
                    .args(["-d", "-f", "-q"])
                    .arg(&tmp_zst)
                    .arg("-o")
                    .arg(&tmp_db)
                    .status()
                    .context("running zstd decompress")?;
                let _ = std::fs::remove_file(&tmp_zst);
                anyhow::ensure!(
                    st_dec.success(),
                    "zstd decompression failed for {}",
                    p.id
                );
                std::fs::rename(&tmp_db, &dest)?;
                println!(
                    "  [ok] {:<16} ({:.1} MB -> {:.1} MB)",
                    format!("{}.db", p.id),
                    p.compressed_bytes as f64 / 1e6,
                    p.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    println!(
        "\nReady in {:.1}s! Multi-pack engine auto-mounts every *.db in {}:\n  texspace query --db {} \"4865 Mission St, San Francisco\"",
        t0.elapsed().as_secs_f64(),
        out_dir.display(),
        out_dir.display()
    );
    Ok(())
}

fn verify_sha256(path: &std::path::Path, expected_hex: &str) -> Result<()> {
    if expected_hex.is_empty() {
        return Ok(());
    }
    let out = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .or_else(|_| std::process::Command::new("sha256sum").arg(path).output());
    if let Ok(o) = out {
        if o.status.success() {
            let text = String::from_utf8_lossy(&o.stdout);
            if let Some(actual) = text.split_whitespace().next() {
                anyhow::ensure!(
                    actual.eq_ignore_ascii_case(expected_hex),
                    "SHA-256 mismatch for {}: expected {}, got {}",
                    path.display(),
                    expected_hex,
                    actual
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod smart_mobile_tests {
    use super::*;

    fn sample_catalog() -> Vec<MobilePackEntry> {
        vec![
            MobilePackEntry {
                id: "world_base".into(),
                name: "Global Base".into(),
                kind: "mobile_world_base".into(),
                path: "world_base.db.zst".into(),
                entities: 108_898,
                addresses: 0,
                raw_bytes: 91_700_000,
                compressed_bytes: 31_700_000,
                sha256: "aaa".into(),
                bbox: vec![-90.0, -180.0, 90.0, 180.0],
            },
            MobilePackEntry {
                id: "sf_bay".into(),
                name: "SF Bay Area".into(),
                kind: "mobile_metro".into(),
                path: "sf_bay.db.zst".into(),
                entities: 119_367,
                addresses: 775_648,
                raw_bytes: 86_800_000,
                compressed_bytes: 27_700_000,
                sha256: "bbb".into(),
                bbox: vec![37.20, -122.60, 38.05, -121.70],
            },
            MobilePackEntry {
                id: "sf_city".into(),
                name: "SF City".into(),
                kind: "mobile_metro".into(),
                path: "sf_city.db.zst".into(),
                entities: 11_040,
                addresses: 244_989,
                raw_bytes: 16_000_000,
                compressed_bytes: 5_200_000,
                sha256: "ccc".into(),
                bbox: vec![37.68, -122.53, 37.84, -122.34],
            },
            MobilePackEntry {
                id: "london".into(),
                name: "Greater London".into(),
                kind: "mobile_metro".into(),
                path: "london.db.zst".into(),
                entities: 333_484,
                addresses: 288_708,
                raw_bytes: 189_800_000,
                compressed_bytes: 43_600_000,
                sha256: "ddd".into(),
                bbox: vec![51.28, -0.52, 51.70, 0.34],
            },
        ]
    }

    #[test]
    fn smart_geo_selects_metro_vs_compact_border_and_fallback() {
        let packs = sample_catalog();

        let p_metro = select_smart_mobile_packs(&packs, 37.7749, -122.4194, false, true, 25.0);
        assert_eq!(p_metro.matched_metro.unwrap().id, "sf_bay");
        let ids: Vec<&str> = p_metro.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["sf_bay", "world_base"]);

        let p_compact = select_smart_mobile_packs(&packs, 37.7749, -122.4194, true, false, 25.0);
        assert_eq!(p_compact.matched_metro.unwrap().id, "sf_city");
        let ids_c: Vec<&str> = p_compact.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids_c, vec!["sf_city"]);

        let p_border = select_smart_mobile_packs(&packs, 38.15, -122.25, false, true, 25.0);
        assert_eq!(p_border.matched_metro.unwrap().id, "sf_bay");

        let p_denver = select_smart_mobile_packs(&packs, 39.7392, -104.9903, false, false, 25.0);
        assert!(p_denver.matched_metro.is_none());
        let ids_d: Vec<&str> = p_denver.selected.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids_d, vec!["world_base"]);
        assert_eq!(p_denver.nearest_metro.unwrap().0.id, "sf_bay");
    }
}
