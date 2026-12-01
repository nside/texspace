mod eval;
mod mcp;
mod osm_sync;
mod serve;
mod txg_cli;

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
    build_metro_pack, build_world_base_pack, export_wasm_pack_data, BuildConfig, GeoIpBuilder,
    GeoIpReader, IndexBuilder, IndexReader, MetroPackConfig, MobileAddressMode, RouterReader,
    ShardInput, TimezoneBuilder, TimezoneReader, WorldBaseConfig,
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

        /// Overture Maps Places TSV file(s) (exported via `scripts/build_global.py`)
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
        /// Building rooftop TSV file(s) (`lat\tlon\tarea_m2`, e.g. from `scripts/build_global_buildings.py`)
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

        /// Also download cadastral `parcels.db` polygon sidecars where available
        #[arg(long)]
        with_parcels: bool,

        /// Also download offline `geoip.db` (DB-IP City Lite + IPtoASN)
        #[arg(long)]
        with_geoip: bool,

        /// Also download offline `tz.db` (all 444 IANA timezone polygons + TZif DST rules)
        #[arg(long)]
        with_tz: bool,

        /// Convenience flag enabling `--with-buildings --with-parcels --with-geoip --with-tz`
        #[arg(long)]
        with_all: bool,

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

    /// Incrementally update an existing `texspace` data directory from a remote or local manifest (SHA-256 diff + atomic swap).
    Update {
        /// Existing texspace index directory to update (e.g. `/var/lib/texspace`)
        #[arg(long, alias = "out")]
        db: PathBuf,

        /// Preview changed shards/sidecars and download size without modifying disk
        #[arg(long, alias = "dry-run")]
        check: bool,

        /// Also enable Tier-2.5 `buildings.db` sidecars (persisted for future updates)
        #[arg(long)]
        with_buildings: bool,

        /// Also enable cadastral `parcels.db` sidecars (persisted for future updates)
        #[arg(long)]
        with_parcels: bool,

        /// Also enable offline `geoip.db` (persisted for future updates)
        #[arg(long)]
        with_geoip: bool,

        /// Also enable offline `tz.db` (persisted for future updates)
        #[arg(long)]
        with_tz: bool,

        /// Convenience flag enabling `--with-buildings --with-parcels --with-geoip --with-tz`
        #[arg(long)]
        with_all: bool,

        /// After upgrading to a newer release, remove stale `osm_delta.db` so live OSM sync starts clean from the new snapshot
        #[arg(long)]
        prune_delta: bool,

        /// Manifest URL or local file path (defaults to the recorded manifest URL or official Cloudflare R2 mirror)
        #[arg(long)]
        manifest: Option<String>,

        /// Number of parallel downloads
        #[arg(long, short = 'j', default_value_t = 4)]
        jobs: usize,

        /// Re-download all installed files even if SHA-256 checksums already match
        #[arg(long)]
        force: bool,
    },

    /// Build ultra-compact offline mobile packs (city/metro bbox packs or global `world_base.db`).
    PackMobile {
        #[command(subcommand)]
        mode: PackMobileMode,
    },

    /// Build a zero-SQLite binary `.txw` / `.txw.zst` city pack for the pure-Rust Browser WASM engine (`texspace-wasm`).
    PackWasm {
        /// Source shard (`core.db`) or multi-shard directory (`data/global`)
        #[arg(long)]
        from: PathBuf,

        /// Pack identifier (e.g. `sf_city`, `nyc_metro`)
        #[arg(long)]
        id: String,

        /// Human-readable pack display name (e.g. `"San Francisco, CA"`)
        #[arg(long)]
        name: String,

        /// Geographic bounding box: `min_lat,min_lon,max_lat,max_lon`
        #[arg(long, allow_hyphen_values = true)]
        bbox: String,

        /// Default fallback locality/region context (e.g. `"San Francisco, CA"`)
        #[arg(long, default_value = "")]
        context: String,

        /// Address storage mode: `compact` (default, parity-aware chord thinning), `full`, or `none`
        #[arg(long, default_value = "compact")]
        address_mode: String,

        /// Output `.txw` or `.txw.zst` path
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Pack SQLite shard(s) (`data/global` or a single `core.db`) into cloud-native HTTP-Range `.txg` archives (`router.txg` + `shards/*.txg`).
    PackTxg {
        /// Source partitioned directory (`data/global`) or single `core.db`
        #[arg(long)]
        from: PathBuf,

        /// Output directory for `router.txg` and `shards/<id>.txg`
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Optional comma-separated subset of shard IDs to pack (e.g. `us_ca,gb_lon,de_be`)
        #[arg(long)]
        shards: Option<String>,

        /// Parallel worker threads
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },

    /// Query a local directory or remote HTTP/HTTPS `.txg` archive directly via HTTP `Range:` requests (zero server).
    Txg {
        /// Local `.txg` directory/file or remote `http(s)://` base URL (e.g. `data/txg` or `https://shards.texspace.dev/txg`)
        #[arg(long)]
        txg: String,

        /// Mode: `search`, `verify`, `autocomplete`, or `reverse`
        #[arg(long, default_value = "search")]
        mode: String,

        /// Query or prefix text (for `search`, `verify`, `autocomplete`)
        query: Option<String>,

        /// Latitude (for `reverse`)
        #[arg(long, allow_hyphen_values = true)]
        lat: Option<f64>,

        /// Longitude (for `reverse`)
        #[arg(long, allow_hyphen_values = true)]
        lon: Option<f64>,

        /// Optional proximity focus latitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lat: Option<f64>,

        /// Optional proximity focus longitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lon: Option<f64>,

        /// Max results to return
        #[arg(long, default_value_t = 5)]
        limit: usize,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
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

        /// Path to ground-truth JSON fixture (e.g. eval/third_party_global_holdout.json)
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

        /// Bias/sort API search results by proximity to the caller's origin IP via offline `geoip.db` when no explicit `focus.point`/`focus.ip` is given (falls back to TEXSPACE_IP_FOCUS, default true)
        #[arg(long, action = clap::ArgAction::Set, value_name = "BOOL")]
        ip_focus: Option<bool>,

        /// Disable default origin-IP proximity biasing (equivalent to `--ip-focus false`; callers can still opt in per request via `focus.ip=auto`)
        #[arg(long, conflicts_with = "ip_focus")]
        no_ip_focus: bool,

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
            with_parcels,
            with_geoip,
            with_tz,
            with_all,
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
                cmd_pull(
                    target_str,
                    &out,
                    with_buildings || with_all,
                    with_parcels || with_all,
                    with_geoip || with_all,
                    with_tz || with_all,
                    list,
                    manifest_url,
                    jobs,
                    force,
                )?;
            }
        }

        Commands::Update {
            db,
            check,
            with_buildings,
            with_parcels,
            with_geoip,
            with_tz,
            with_all,
            prune_delta,
            manifest,
            jobs,
            force,
        } => {
            cmd_update(
                &db,
                check,
                with_buildings || with_all,
                with_parcels || with_all,
                with_geoip || with_all,
                with_tz || with_all,
                prune_delta,
                manifest.as_deref(),
                jobs,
                force,
            )?;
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

        Commands::PackWasm {
            from,
            id,
            name,
            bbox,
            context,
            address_mode,
            out,
        } => {
            let t0 = Instant::now();
            let parsed_bbox = parse_bbox_arg(&bbox)?;
            let addr_mode = MobileAddressMode::from_str(&address_mode)?;
            let fallback_ctx = if context.trim().is_empty() {
                name.as_str()
            } else {
                context.trim()
            };
            let (raw_ents, raw_addrs, addrs_in) =
                export_wasm_pack_data(&from, parsed_bbox, fallback_ctx, addr_mode)?;
            let header = texspace_wasm::PackHeader {
                id: id.clone(),
                name: name.clone(),
                bbox: [parsed_bbox.0, parsed_bbox.1, parsed_bbox.2, parsed_bbox.3],
                entities: raw_ents.len() as u32,
                addresses: raw_addrs.len() as u32,
            };
            let wasm_ents: Vec<texspace_wasm::WasmEntity> = raw_ents
                .into_iter()
                .map(|e| texspace_wasm::WasmEntity {
                    layer: e.layer,
                    lat: e.lat,
                    lon: e.lon,
                    pop_u8: e.pop_u8,
                    name: e.name,
                    context: e.context,
                    norm: e.norm,
                })
                .collect();
            let wasm_addrs: Vec<texspace_wasm::WasmAddress> = raw_addrs
                .into_iter()
                .map(|a| texspace_wasm::WasmAddress {
                    street_idx: a.street_idx,
                    lat: a.lat,
                    lon: a.lon,
                    hn: a.hn,
                    hn_norm: String::new(),
                    hn_num: None,
                    postcode: a.postcode,
                })
                .collect();
            let encoded = texspace_wasm::encode_txw(&header, &wasm_ents, &wasm_addrs);
            let raw_bytes = encoded.len();
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let out_bytes = if out
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zst"))
            {
                let tmp_raw = out.with_extension("txw.tmp");
                std::fs::write(&tmp_raw, &encoded)?;
                let st = std::process::Command::new("zstd")
                    .args(["-12", "-T0", "--force", "-q"])
                    .arg(&tmp_raw)
                    .arg("-o")
                    .arg(&out)
                    .status()
                    .context("running `zstd` to compress .txw.zst pack")?;
                let _ = std::fs::remove_file(&tmp_raw);
                anyhow::ensure!(st.success(), "zstd compression failed for {}", out.display());
                std::fs::metadata(&out)?.len() as usize
            } else {
                std::fs::write(&out, &encoded)?;
                raw_bytes
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "id": id,
                    "name": name,
                    "bbox": [parsed_bbox.0, parsed_bbox.1, parsed_bbox.2, parsed_bbox.3],
                    "entities": header.entities,
                    "addresses_input": addrs_in,
                    "addresses_kept": header.addresses,
                    "raw_bytes": raw_bytes,
                    "out_bytes": out_bytes,
                    "elapsed_secs": (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0,
                }))?
            );
        }

        Commands::PackTxg {
            from,
            out,
            shards,
            jobs,
        } => {
            txg_cli::run_pack_txg(&from, &out, shards.as_deref(), jobs)?;
        }

        Commands::Txg {
            txg,
            mode,
            query,
            lat,
            lon,
            focus_lat,
            focus_lon,
            limit,
            json,
        } => {
            txg_cli::run_txg_query(
                &txg,
                &mode,
                query.as_deref(),
                lat,
                lon,
                focus_lat,
                focus_lon,
                limit,
                json,
            )?;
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
            ip_focus,
            no_ip_focus,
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
            let ip_focus_default = if no_ip_focus {
                false
            } else if let Some(v) = ip_focus {
                v
            } else {
                std::env::var("TEXSPACE_IP_FOCUS")
                    .ok()
                    .and_then(|raw| parse_env_bool(&raw))
                    .unwrap_or(true)
            };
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
                    ip_focus_default,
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
    if eval::is_txg_path(&db) {
        return run_batch_txg(db, input, output, query_col, threads, limit, stats);
    }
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

fn run_batch_txg(
    db: PathBuf,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    query_col: Option<String>,
    threads: usize,
    limit: usize,
    stats: bool,
) -> Result<()> {
    use std::path::Path;
    use texspace_txg::{
        FileRangeSource, TxgCache, TxgQueryOptions, TxgTarget, run_sync, step_search,
    };

    let t0 = Instant::now();
    let (base_dir, target) = if db.file_name().and_then(|s| s.to_str()) == Some("router.txg") {
        (
            db.parent().unwrap_or(Path::new(".")).to_path_buf(),
            TxgTarget::Routed {
                router_path: "router.txg".to_string(),
            },
        )
    } else if db
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("txg"))
    {
        let name = db
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("shard.txg")
            .to_string();
        (
            db.parent().unwrap_or(Path::new(".")).to_path_buf(),
            TxgTarget::SingleShard { shard_path: name },
        )
    } else {
        (
            db.clone(),
            TxgTarget::Routed {
                router_path: "router.txg".to_string(),
            },
        )
    };
    let src = FileRangeSource::new(&base_dir);
    let txg_opts = TxgQueryOptions {
        limit,
        ..TxgQueryOptions::default()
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
        let rows: Vec<csv::StringRecord> =
            rdr.records().collect::<std::result::Result<_, _>>()?;
        let n = rows.len();

        let geocode_one = |cache: &mut TxgCache, rec: &csv::StringRecord| -> Vec<String> {
            let q = rec.get(q_col_idx).unwrap_or("");
            let mut out_row: Vec<String> = rec.iter().map(String::from).collect();
            match run_sync(cache, &src, |c| step_search(&target, c, q, &txg_opts)) {
                Ok(resp) => {
                    if let Some(top) = resp.results.first() {
                        out_row.push(format!("{:.6}", top.lat));
                        out_row.push(format!("{:.6}", top.lon));
                        out_row.push(top.label.clone());
                        out_row.push(top.layer.clone());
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
            Some(tp) => tp.install(|| {
                rows.par_iter()
                    .map_init(TxgCache::new, |c, rec| geocode_one(c, rec))
                    .collect()
            }),
            None => {
                let mut c = TxgCache::new();
                rows.iter().map(|rec| geocode_one(&mut c, rec)).collect()
            }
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
                "[batch TXG CSV] geocoded {n} rows in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
                qps * 60.0
            );
        }
        return Ok(());
    }

    // NDJSON mode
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
    let eval_one = |cache: &mut TxgCache, (id, query): &(String, String)| -> Result<serde_json::Value> {
        let qt0 = Instant::now();
        let resp = run_sync(cache, &src, |c| step_search(&target, c, query, &txg_opts))?;
        let ms = qt0.elapsed().as_secs_f64() * 1000.0;
        let mut val = serde_json::json!({
            "query": query,
            "ms": (ms * 100.0).round() / 100.0,
            "results": resp.results,
            "range_stats": resp.range_stats,
        });
        if !id.is_empty() {
            val["id"] = serde_json::json!(id);
        }
        Ok(val)
    };

    let out_vals: Vec<Result<serde_json::Value>> = match &pool {
        Some(tp) => tp.install(|| {
            lines_in
                .par_iter()
                .map_init(TxgCache::new, |c, item| eval_one(c, item))
                .collect()
        }),
        None => {
            let mut c = TxgCache::new();
            lines_in.iter().map(|item| eval_one(&mut c, item)).collect()
        }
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
            "[batch TXG NDJSON] geocoded {n} queries in {secs:.2}s ({qps:.0} q/s | {:.0} addr/min)",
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

fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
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
    #[serde(default)]
    buildings: Option<PullArtifact>,
    #[serde(default)]
    parcels: Option<PullArtifact>,
}

#[derive(serde::Deserialize)]
struct PullManifest {
    release: String,
    mirrors: Vec<String>,
    presets: std::collections::BTreeMap<String, Vec<String>>,
    router: Option<PullArtifact>,
    #[serde(default)]
    geoip: Option<PullArtifact>,
    #[serde(default)]
    tz: Option<PullArtifact>,
    shards: std::collections::BTreeMap<String, PullShardEntry>,
}

const DEFAULT_MANIFEST_URL: &str = "https://shards.texspace.dev/latest.json";
const LOCAL_STATE_FILENAME: &str = ".texspace-manifest.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct LocalPullState {
    schema_version: u32,
    release: String,
    manifest_url: String,
    #[serde(default)]
    preset: Option<String>,
    shards: Vec<String>,
    #[serde(default)]
    with_buildings: bool,
    #[serde(default)]
    with_parcels: bool,
    #[serde(default)]
    with_geoip: bool,
    #[serde(default)]
    with_tz: bool,
    /// Relative artifact key (e.g. `"router.db"`, `"geoip.db"`, `"shards/us_ca/core.db"`)
    /// -> verified remote compressed `.zst` SHA-256 hex digest.
    #[serde(default)]
    files: std::collections::BTreeMap<String, String>,
}

fn load_local_pull_state(dir: &std::path::Path) -> Result<Option<LocalPullState>> {
    let path = dir.join(LOCAL_STATE_FILENAME);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)
        .with_context(|| format!("reading local pull state {}", path.display()))?;
    let state: LocalPullState = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing local pull state {}", path.display()))?;
    Ok(Some(state))
}

fn save_local_pull_state(dir: &std::path::Path, state: &LocalPullState) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(LOCAL_STATE_FILENAME);
    let tmp = dir.join(format!("{LOCAL_STATE_FILENAME}.tmp"));
    let json = serde_json::to_vec_pretty(state)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Infer installed shards & optional sidecars for directories created before `.texspace-manifest.json` existed.
fn infer_local_pull_state(dir: &std::path::Path, manifest_url: &str) -> Result<LocalPullState> {
    let mut shards = Vec::new();
    let mut with_buildings = false;
    let mut with_parcels = false;
    let shards_dir = dir.join("shards");
    if shards_dir.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&shards_dir)?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let sdir = entry.path();
            if sdir.is_dir() && sdir.join("core.db").exists() {
                shards.push(entry.file_name().to_string_lossy().into_owned());
                if sdir.join("buildings.db").exists() {
                    with_buildings = true;
                }
                if sdir.join("parcels.db").exists() {
                    with_parcels = true;
                }
            }
        }
    }
    Ok(LocalPullState {
        schema_version: 1,
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: None,
        shards,
        with_buildings,
        with_parcels,
        with_geoip: dir.join("geoip.db").exists(),
        with_tz: dir.join("tz.db").exists(),
        files: std::collections::BTreeMap::new(),
    })
}

fn fetch_pull_manifest(manifest_url: &str) -> Result<(PullManifest, String)> {
    let raw = if let Some(local) = manifest_url.strip_prefix("file://") {
        std::fs::read(local).with_context(|| format!("reading local manifest {local}"))?
    } else if !manifest_url.starts_with("http://") && !manifest_url.starts_with("https://") {
        std::fs::read(manifest_url)
            .with_context(|| format!("reading local manifest {manifest_url}"))?
    } else {
        let manifest_out = std::process::Command::new("curl")
            .args(["-fsSL", manifest_url])
            .output()
            .context("failed to run `curl` (install curl to use `texspace pull` / `update`)")?;
        anyhow::ensure!(
            manifest_out.status.success(),
            "failed to fetch manifest {}: {}",
            manifest_url,
            String::from_utf8_lossy(&manifest_out.stderr).trim()
        );
        manifest_out.stdout
    };
    let manifest: PullManifest =
        serde_json::from_slice(&raw).context("parsing remote manifest.json")?;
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
    Ok((manifest, base_url))
}

fn ensure_zstd_available() -> Result<()> {
    let zstd_ok = std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    anyhow::ensure!(
        zstd_ok,
        "`zstd` binary not found in PATH (install via `brew install zstd` or `apt install zstd`)"
    );
    Ok(())
}

fn download_and_install_artifact(
    base_url: &str,
    label: &str,
    dest: &std::path::Path,
    art: &PullArtifact,
) -> Result<()> {
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p)?;
    }
    let tmp_zst = dest.with_extension("db.zst.part");
    let tmp_db = dest.with_extension("db.part");
    let url = format!("{base_url}/{}", art.path);

    if let Some(local_src) = url.strip_prefix("file://") {
        std::fs::copy(local_src, &tmp_zst)
            .with_context(|| format!("copying local artifact {local_src}"))?;
    } else if !url.starts_with("http://") && !url.starts_with("https://") {
        std::fs::copy(&url, &tmp_zst).with_context(|| format!("copying local artifact {url}"))?;
    } else {
        // Append a content-hash query tag so immutable CDN edge caches never serve a stale blob
        // after an in-place shard refresh under the same release prefix.
        let fetch_url = if !art.sha256.is_empty() && !url.contains('?') {
            let tag: String = art.sha256.chars().take(12).collect();
            format!("{url}?v={tag}")
        } else {
            url.clone()
        };
        let st = std::process::Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&tmp_zst)
            .arg(&fetch_url)
            .status()
            .with_context(|| format!("downloading {fetch_url}"))?;
        anyhow::ensure!(st.success(), "curl failed for {fetch_url}");
    }

    if let Err(e) = verify_sha256(&tmp_zst, &art.sha256) {
        let _ = std::fs::remove_file(&tmp_zst);
        return Err(e);
    }

    let st_dec = std::process::Command::new("zstd")
        .args(["-d", "-f", "-q"])
        .arg(&tmp_zst)
        .arg("-o")
        .arg(&tmp_db)
        .status()
        .context("running zstd decompress")?;
    let _ = std::fs::remove_file(&tmp_zst);
    if !st_dec.success() {
        let _ = std::fs::remove_file(&tmp_db);
        bail!("zstd decompression failed for {label}");
    }
    std::fs::rename(&tmp_db, dest)?;
    Ok(())
}

fn rebuild_local_router_atomic(out_dir: &std::path::Path) -> Result<()> {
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
    let router_tmp = out_dir.join("router.db.part");
    let _ = std::fs::remove_file(&router_tmp);
    let rep = build_router_db(&inputs, &router_tmp)?;
    std::fs::rename(&router_tmp, &router_out)?;
    println!(
        "Built local router.db ({:.1} MB, {} shards) in {:.2}s",
        rep.db_size_bytes as f64 / (1024.0 * 1024.0),
        rep.shards,
        rep.elapsed_secs
    );
    Ok(())
}

struct PlannedArtifact<'a> {
    rel_key: String,
    label: String,
    dest: PathBuf,
    art: &'a PullArtifact,
    reason: &'static str,
}

fn collect_desired_artifacts<'a>(
    dir: &std::path::Path,
    selected: &[String],
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    manifest: &'a PullManifest,
) -> (bool, Vec<(String, String, PathBuf, &'a PullArtifact)>) {
    let full_planet = selected.len() == manifest.shards.len() && manifest.router.is_some();
    let mut out = Vec::new();
    if full_planet {
        if let Some(router_art) = manifest.router.as_ref() {
            out.push((
                "router.db".to_string(),
                "router.db".to_string(),
                dir.join("router.db"),
                router_art,
            ));
        }
    }
    if with_geoip {
        if let Some(geoip_art) = manifest.geoip.as_ref() {
            out.push((
                "geoip.db".to_string(),
                "geoip.db".to_string(),
                dir.join("geoip.db"),
                geoip_art,
            ));
        }
    }
    if with_tz {
        if let Some(tz_art) = manifest.tz.as_ref() {
            out.push((
                "tz.db".to_string(),
                "tz.db".to_string(),
                dir.join("tz.db"),
                tz_art,
            ));
        }
    }
    for sid in selected {
        if let Some(entry) = manifest.shards.get(sid) {
            out.push((
                format!("shards/{sid}/core.db"),
                format!("{sid}/core.db"),
                dir.join("shards").join(sid).join("core.db"),
                &entry.core,
            ));
            if with_buildings {
                if let Some(bldg) = entry.buildings.as_ref() {
                    out.push((
                        format!("shards/{sid}/buildings.db"),
                        format!("{sid}/buildings.db"),
                        dir.join("shards").join(sid).join("buildings.db"),
                        bldg,
                    ));
                }
            }
            if with_parcels {
                if let Some(parcels) = entry.parcels.as_ref() {
                    out.push((
                        format!("shards/{sid}/parcels.db"),
                        format!("{sid}/parcels.db"),
                        dir.join("shards").join(sid).join("parcels.db"),
                        parcels,
                    ));
                }
            }
        }
    }
    (full_planet, out)
}

#[allow(clippy::too_many_arguments)]
fn plan_incremental_updates<'a>(
    dir: &std::path::Path,
    state: &LocalPullState,
    selected: &[String],
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    manifest: &'a PullManifest,
    force: bool,
) -> (bool, Vec<PlannedArtifact<'a>>, Vec<(String, String)>) {
    let (full_planet, desired) = collect_desired_artifacts(
        dir,
        selected,
        with_buildings,
        with_parcels,
        with_geoip,
        with_tz,
        manifest,
    );
    let mut to_download = Vec::new();
    let mut up_to_date: Vec<(String, String)> = Vec::new();
    for (rel_key, label, dest, art) in desired {
        let local_size = dest.metadata().map(|m| m.len()).ok();
        let recorded_sha = state.files.get(&rel_key).map(String::as_str);
        if !force {
            match (local_size, recorded_sha) {
                (Some(sz), Some(sha)) if sz == art.raw_bytes && sha == art.sha256 => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                // Seamless first migration for directories created before `.texspace-manifest.json` existed.
                (Some(sz), None) if state.release.is_empty() && sz == art.raw_bytes => {
                    up_to_date.push((rel_key, art.sha256.clone()));
                    continue;
                }
                _ => {}
            }
        }
        let reason = if force {
            "forced"
        } else if local_size.is_none() {
            "new"
        } else if recorded_sha.is_some_and(|sha| sha != art.sha256) {
            "changed"
        } else {
            "size-mismatch"
        };
        to_download.push(PlannedArtifact {
            rel_key,
            label,
            dest,
            art,
            reason,
        });
    }
    (full_planet, to_download, up_to_date)
}

#[allow(clippy::too_many_arguments)]
fn cmd_pull(
    target: &str,
    out_dir: &std::path::Path,
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    list_only: bool,
    manifest_url: &str,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    let (manifest, base_url) = fetch_pull_manifest(manifest_url)?;

    if list_only {
        println!(
            "texspace release {} ({} shards available)\nMirror: {}\n",
            manifest.release,
            manifest.shards.len(),
            base_url
        );
        println!(
            "{:<12} {:>6} {:>12} {:>14} {:>12}",
            "Preset", "Shards", "Core (zstd)", "+Buildings", "+Parcels"
        );
        println!("{}", "-".repeat(62));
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
            let parcel_zst: u64 = sids
                .iter()
                .filter_map(|s| manifest.shards.get(s))
                .filter_map(|e| e.parcels.as_ref())
                .map(|p| p.compressed_bytes)
                .sum();
            let router_add = if name == "planet" {
                manifest.router.as_ref().map(|r| r.compressed_bytes).unwrap_or(0)
            } else {
                0
            };
            println!(
                "{:<12} {:>6} {:>9.2} GB {:>11.2} GB {:>9.2} GB",
                name,
                sids.len(),
                (core_zst + router_add) as f64 / 1e9,
                (core_zst + bldg_zst + router_add) as f64 / 1e9,
                parcel_zst as f64 / 1e9
            );
        }
        if let Some(g) = manifest.geoip.as_ref() {
            println!(
                "\nOptional --with-geoip: geoip.db ({:.1} MB zstd -> {:.1} MB)",
                g.compressed_bytes as f64 / 1e6,
                g.raw_bytes as f64 / 1e6
            );
        }
        if let Some(t) = manifest.tz.as_ref() {
            println!(
                "Optional --with-tz:    tz.db    ({:.1} MB zstd -> {:.1} MB)",
                t.compressed_bytes as f64 / 1e6,
                t.raw_bytes as f64 / 1e6
            );
        }
        return Ok(());
    }

    // Resolve presets + explicit shard IDs
    let pieces: Vec<&str> = target
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let single_preset = if pieces.len() == 1 && manifest.presets.contains_key(pieces[0]) {
        Some(pieces[0].to_string())
    } else {
        None
    };
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for piece in pieces {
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
    ensure_zstd_available()?;

    if with_geoip && manifest.geoip.is_none() {
        eprintln!("warning: manifest does not include geoip.db");
    }
    if with_tz && manifest.tz.is_none() {
        eprintln!("warning: manifest does not include tz.db");
    }

    let existing_state = load_local_pull_state(out_dir)?.unwrap_or_else(|| LocalPullState {
        schema_version: 1,
        release: String::new(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.clone(),
        shards: Vec::new(),
        with_buildings: false,
        with_parcels: false,
        with_geoip: false,
        with_tz: false,
        files: std::collections::BTreeMap::new(),
    });

    let (full_planet, to_download, up_to_date) = plan_incremental_updates(
        out_dir,
        &existing_state,
        &selected,
        with_buildings,
        with_parcels,
        with_geoip,
        with_tz,
        &manifest,
        force,
    );

    let total_zst: u64 = to_download.iter().map(|p| p.art.compressed_bytes).sum();
    let total_raw: u64 = to_download.iter().map(|p| p.art.raw_bytes).sum();
    println!(
        "Pulling texspace {} ({} shards: {} to download [{:.2} GB -> {:.2} GB], {} cached) -> {}",
        manifest.release,
        selected.len(),
        to_download.len(),
        total_zst as f64 / 1e9,
        total_raw as f64 / 1e9,
        up_to_date.len(),
        out_dir.display()
    );

    let mut merged_shards = existing_state.shards.clone();
    for sid in &selected {
        if !merged_shards.contains(sid) {
            merged_shards.push(sid.clone());
        }
    }
    merged_shards.sort();

    let mut next_state = LocalPullState {
        schema_version: 1,
        release: manifest.release.clone(),
        manifest_url: manifest_url.to_string(),
        preset: single_preset.or(existing_state.preset),
        shards: merged_shards,
        with_buildings: existing_state.with_buildings || with_buildings,
        with_parcels: existing_state.with_parcels || with_parcels,
        with_geoip: existing_state.with_geoip || with_geoip,
        with_tz: existing_state.with_tz || with_tz,
        files: existing_state.files,
    };
    for (rel_key, sha) in &up_to_date {
        next_state.files.insert(rel_key.clone(), sha.clone());
    }
    let state_lock = std::sync::Mutex::new(next_state);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_and_install_artifact(&base_url, &plan.label, &plan.dest, plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(out_dir, &st);
                }
                println!(
                    "  [ok] {:<28} ({:.1} MB -> {:.1} MB)",
                    plan.label,
                    plan.art.compressed_bytes as f64 / 1e6,
                    plan.art.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let final_state = state_lock.into_inner().unwrap();
    save_local_pull_state(out_dir, &final_state)?;

    // For regional pulls, build a compact local router.db across all locally downloaded shards.
    if !full_planet {
        rebuild_local_router_atomic(out_dir)?;
    }

    println!(
        "\nReady in {:.1}s! Update anytime with:\n  texspace update --db {}",
        t0.elapsed().as_secs_f64(),
        out_dir.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_update(
    db_dir: &std::path::Path,
    check_only: bool,
    with_buildings: bool,
    with_parcels: bool,
    with_geoip: bool,
    with_tz: bool,
    prune_delta: bool,
    manifest_override: Option<&str>,
    jobs: usize,
    force: bool,
) -> Result<()> {
    let t0 = Instant::now();
    anyhow::ensure!(
        db_dir.is_dir(),
        "directory `{}` does not exist — run `texspace pull <preset> --out {}` first",
        db_dir.display(),
        db_dir.display()
    );

    let mut state = match load_local_pull_state(db_dir)? {
        Some(s) => s,
        None => {
            let inferred = infer_local_pull_state(
                db_dir,
                manifest_override.unwrap_or(DEFAULT_MANIFEST_URL),
            )?;
            anyhow::ensure!(
                !inferred.shards.is_empty() || inferred.with_geoip || inferred.with_tz,
                "no shards or sidecars found in `{}` — run `texspace pull <preset> --out {}` first",
                db_dir.display(),
                db_dir.display()
            );
            inferred
        }
    };

    let manifest_url = manifest_override
        .map(str::to_string)
        .unwrap_or_else(|| {
            if state.manifest_url.is_empty() {
                DEFAULT_MANIFEST_URL.to_string()
            } else {
                state.manifest_url.clone()
            }
        });
    let (manifest, base_url) = fetch_pull_manifest(&manifest_url)?;

    let eff_buildings = state.with_buildings || with_buildings;
    let eff_parcels = state.with_parcels || with_parcels;
    let eff_geoip = state.with_geoip || with_geoip;
    let eff_tz = state.with_tz || with_tz;

    // Expand preset if recorded (automatically picks up newly added shards in `planet`/`eu`/etc.)
    let mut selected: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(ref preset_name) = state.preset {
        if let Some(preset_sids) = manifest.presets.get(preset_name) {
            for sid in preset_sids {
                if seen.insert(sid.clone()) {
                    selected.push(sid.clone());
                }
            }
        }
    }
    for sid in &state.shards {
        if manifest.shards.contains_key(sid) && seen.insert(sid.clone()) {
            selected.push(sid.clone());
        }
    }
    selected.sort();

    let (full_planet, to_download, up_to_date) = plan_incremental_updates(
        db_dir,
        &state,
        &selected,
        eff_buildings,
        eff_parcels,
        eff_geoip,
        eff_tz,
        &manifest,
        force,
    );

    let prev_release = if state.release.is_empty() {
        "untracked".to_string()
    } else {
        state.release.clone()
    };
    let dl_zst: u64 = to_download.iter().map(|p| p.art.compressed_bytes).sum();
    let dl_raw: u64 = to_download.iter().map(|p| p.art.raw_bytes).sum();

    println!(
        "texspace update: {} ({} -> {}) | {} to update ({:.2} GB download -> {:.2} GB), {} up-to-date",
        db_dir.display(),
        prev_release,
        manifest.release,
        to_download.len(),
        dl_zst as f64 / 1e9,
        dl_raw as f64 / 1e9,
        up_to_date.len()
    );

    if check_only {
        for p in &to_download {
            println!(
                "  [{:<13}] {:<28} ({:.1} MB zstd -> {:.1} MB)",
                p.reason,
                p.label,
                p.art.compressed_bytes as f64 / 1e6,
                p.art.raw_bytes as f64 / 1e6
            );
        }
        if to_download.is_empty() {
            println!("Already up-to-date!");
        }
        return Ok(());
    }

    if to_download.is_empty() {
        // Persist `.texspace-manifest.json` on legacy migration or release metadata refresh
        state.release = manifest.release.clone();
        state.manifest_url = manifest_url;
        state.shards = selected;
        state.with_buildings = eff_buildings;
        state.with_parcels = eff_parcels;
        state.with_geoip = eff_geoip;
        state.with_tz = eff_tz;
        for (rel_key, sha) in up_to_date {
            state.files.insert(rel_key, sha);
        }
        save_local_pull_state(db_dir, &state)?;
        println!("Already up-to-date ({:.2}s).", t0.elapsed().as_secs_f64());
        return Ok(());
    }

    ensure_zstd_available()?;

    let needs_router_rebuild = !full_planet
        && to_download
            .iter()
            .any(|p| p.rel_key.ends_with("/core.db") || p.rel_key.ends_with("/parcels.db"));

    state.manifest_url = manifest_url;
    state.shards = selected;
    state.with_buildings = eff_buildings;
    state.with_parcels = eff_parcels;
    state.with_geoip = eff_geoip;
    state.with_tz = eff_tz;
    for (rel_key, sha) in up_to_date {
        state.files.insert(rel_key, sha);
    }
    let state_lock = std::sync::Mutex::new(state);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.clamp(1, 16))
        .build()?;
    let results: Vec<Result<()>> = pool.install(|| {
        to_download
            .par_iter()
            .map(|plan| {
                download_and_install_artifact(&base_url, &plan.label, &plan.dest, plan.art)?;
                {
                    let mut st = state_lock.lock().unwrap();
                    st.files
                        .insert(plan.rel_key.clone(), plan.art.sha256.clone());
                    let _ = save_local_pull_state(db_dir, &st);
                }
                println!(
                    "  [updated:{:<7}] {:<28} ({:.1} MB -> {:.1} MB)",
                    plan.reason,
                    plan.label,
                    plan.art.compressed_bytes as f64 / 1e6,
                    plan.art.raw_bytes as f64 / 1e6
                );
                Ok(())
            })
            .collect()
    });
    for r in results {
        r?;
    }

    let mut final_state = state_lock.into_inner().unwrap();
    let release_upgraded = !final_state.release.is_empty() && final_state.release != manifest.release;
    final_state.release = manifest.release.clone();
    save_local_pull_state(db_dir, &final_state)?;

    if needs_router_rebuild {
        rebuild_local_router_atomic(db_dir)?;
    }

    if prune_delta && (release_upgraded || prev_release == "untracked") {
        let delta_path = db_dir.join("osm_delta.db");
        if delta_path.exists() {
            std::fs::remove_file(&delta_path)?;
            println!("Pruned stale {} after snapshot upgrade.", delta_path.display());
        }
    }

    println!(
        "\nUpdated {} file(s) to {} in {:.1}s!",
        to_download.len(),
        manifest.release,
        t0.elapsed().as_secs_f64()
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
    if let Some(wb) = world_base {
        if include_world_base || matched_metro.is_none() {
            selected.push(wb);
        }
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
            "{:<14} {:>9} {:>9} {:>10} {:>10}  Region",
            "Pack ID", "zstd MB", "Raw MB", "Entities", "Rooftops"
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

    #[test]
    fn incremental_update_plans_sha256_diff_atomic_swap_and_legacy_migration() {
        let base = std::env::temp_dir().join(format!(
            "texspace_update_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let mirror_v1 = base.join("mirror/v1");
        let mirror_v2 = base.join("mirror/v2");
        let out_dir = base.join("installed");
        std::fs::create_dir_all(mirror_v1.join("shards/a")).unwrap();
        std::fs::create_dir_all(mirror_v1.join("shards/b")).unwrap();
        std::fs::create_dir_all(mirror_v2.join("shards/a")).unwrap();
        std::fs::create_dir_all(mirror_v2.join("shards/b")).unwrap();

        // Build tiny valid SQLite shard DBs so `rebuild_local_router_atomic` also runs end-to-end!
        let make_zst = |raw_path: &std::path::Path, zst_path: &std::path::Path| -> (u64, u64, String) {
            let raw_bytes = std::fs::metadata(raw_path).unwrap().len();
            let st = std::process::Command::new("zstd")
                .args(["-3", "-f", "-q"])
                .arg(raw_path)
                .arg("-o")
                .arg(zst_path)
                .status()
                .unwrap();
            assert!(st.success());
            let comp_bytes = std::fs::metadata(zst_path).unwrap().len();
            // Compute SHA-256 via shasum/sha256sum helper matching verify_sha256
            let out = std::process::Command::new("shasum")
                .args(["-a", "256"])
                .arg(zst_path)
                .output()
                .or_else(|_| {
                    std::process::Command::new("sha256sum")
                        .arg(zst_path)
                        .output()
                })
                .unwrap();
            assert!(out.status.success());
            let sha = String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            (raw_bytes, comp_bytes, sha)
        };

        let build_tiny_shard = |path: &std::path::Path, city: &str, lat: f64, lon: f64| {
            let b = IndexBuilder::new(BuildConfig::default());
            b.build(
                path,
                vec![texspace_ingest::RawEntity {
                    source: texspace_ingest::Source::Wof,
                    layer: texspace_ingest::Layer::Locality,
                    source_id: format!("wof:{city}"),
                    name: city.to_string(),
                    shortcode: String::new(),
                    lat,
                    lon,
                    popularity: 0.8,
                    attributes: vec![city.to_lowercase()],
                    parents: vec![],
                    geometry: geo::Geometry::Point(geo::Point::new(lon, lat)),
                    point_radius_m: 1000.0,
                }],
                vec![],
                vec![],
            )
            .unwrap();
        };

        let raw_a1 = base.join("raw_a1.db");
        let raw_b1 = base.join("raw_b1.db");
        let raw_b2 = base.join("raw_b2.db");
        build_tiny_shard(&raw_a1, "Alpha", 37.0, -122.0);
        build_tiny_shard(&raw_b1, "Beta", 40.0, -74.0);
        build_tiny_shard(&raw_b2, "BetaUpdated", 40.1, -74.1);

        let a1_zst = mirror_v1.join("shards/a/core.db.zst");
        let b1_zst = mirror_v1.join("shards/b/core.db.zst");
        let (a1_raw, a1_cmp, a1_sha) = make_zst(&raw_a1, &a1_zst);
        let (b1_raw, b1_cmp, b1_sha) = make_zst(&raw_b1, &b1_zst);

        // v2 keeps shard `a` identical and updates ONLY shard `b`
        let a2_zst = mirror_v2.join("shards/a/core.db.zst");
        std::fs::copy(&a1_zst, &a2_zst).unwrap();
        let b2_zst = mirror_v2.join("shards/b/core.db.zst");
        let (b2_raw, b2_cmp, b2_sha) = make_zst(&raw_b2, &b2_zst);
        assert_ne!(b1_sha, b2_sha);

        let m1_path = base.join("latest.json");
        let m1 = serde_json::json!({
            "release": "v2026.11",
            "mirrors": [format!("file://{}", mirror_v1.display())],
            "presets": {"ab": ["a", "b"]},
            "shards": {
                "a": {"core": {"path": "shards/a/core.db.zst", "raw_bytes": a1_raw, "compressed_bytes": a1_cmp, "sha256": a1_sha}},
                "b": {"core": {"path": "shards/b/core.db.zst", "raw_bytes": b1_raw, "compressed_bytes": b1_cmp, "sha256": b1_sha}},
            }
        });
        std::fs::write(&m1_path, serde_json::to_vec_pretty(&m1).unwrap()).unwrap();
        let m_url = format!("file://{}", m1_path.display());

        // 1. Initial pull writes shards + router.db + .texspace-manifest.json
        cmd_pull("ab", &out_dir, false, false, false, false, false, &m_url, 2, false).unwrap();
        let st1 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st1.release, "v2026.11");
        assert_eq!(st1.preset.as_deref(), Some("ab"));
        assert_eq!(st1.files.get("shards/a/core.db").map(String::as_str), Some(a1_sha.as_str()));
        assert_eq!(st1.files.get("shards/b/core.db").map(String::as_str), Some(b1_sha.as_str()));
        assert!(out_dir.join("router.db").exists());

        // 2. Publish v2026.12 where ONLY shard `b` changed
        let m2 = serde_json::json!({
            "release": "v2026.12",
            "mirrors": [format!("file://{}", mirror_v2.display())],
            "presets": {"ab": ["a", "b"]},
            "shards": {
                "a": {"core": {"path": "shards/a/core.db.zst", "raw_bytes": a1_raw, "compressed_bytes": a1_cmp, "sha256": a1_sha}},
                "b": {"core": {"path": "shards/b/core.db.zst", "raw_bytes": b2_raw, "compressed_bytes": b2_cmp, "sha256": b2_sha}},
            }
        });
        std::fs::write(&m1_path, serde_json::to_vec_pretty(&m2).unwrap()).unwrap();

        // Plant a dummy osm_delta.db to verify --prune-delta removes it on release upgrade
        let delta_file = out_dir.join("osm_delta.db");
        std::fs::write(&delta_file, b"stale").unwrap();

        // 3. Dry-run `--check` leaves disk & state untouched, plans ONLY shard `b`
        let (mf2, _) = fetch_pull_manifest(&m_url).unwrap();
        let (_, plan, kept) = plan_incremental_updates(
            &out_dir, &st1, &st1.shards, false, false, false, false, &mf2, false,
        );
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].rel_key, "shards/b/core.db");
        assert_eq!(plan[0].reason, "changed");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].0, "shards/a/core.db");

        cmd_update(&out_dir, true, false, false, false, false, true, None, 2, false).unwrap();
        assert!(delta_file.exists(), "--check must not modify disk");
        assert_eq!(load_local_pull_state(&out_dir).unwrap().unwrap().release, "v2026.11");

        // 4. Real incremental update swaps ONLY shard `b`, keeps shard `a`, updates state & prunes delta!
        let a_mtime_before = std::fs::metadata(out_dir.join("shards/a/core.db")).unwrap().modified().unwrap();
        cmd_update(&out_dir, false, false, false, false, false, true, None, 2, false).unwrap();
        let a_mtime_after = std::fs::metadata(out_dir.join("shards/a/core.db")).unwrap().modified().unwrap();
        assert_eq!(a_mtime_before, a_mtime_after, "unchanged shard `a` must not be touched");
        assert!(!delta_file.exists(), "--prune-delta should clear stale osm_delta.db on release upgrade");
        let st2 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st2.release, "v2026.12");
        assert_eq!(st2.files.get("shards/b/core.db").map(String::as_str), Some(b2_sha.as_str()));

        // 5. Legacy directory migration (without `.texspace-manifest.json`) auto-infers installed shards
        std::fs::remove_file(out_dir.join(LOCAL_STATE_FILENAME)).unwrap();
        let inferred = infer_local_pull_state(&out_dir, &m_url).unwrap();
        assert_eq!(inferred.shards, vec!["a", "b"]);
        cmd_update(&out_dir, false, false, false, false, false, false, Some(&m_url), 2, false).unwrap();
        let st3 = load_local_pull_state(&out_dir).unwrap().unwrap();
        assert_eq!(st3.release, "v2026.12");
        assert_eq!(st3.files.len(), 2);

        let _ = std::fs::remove_dir_all(&base);
    }
}
