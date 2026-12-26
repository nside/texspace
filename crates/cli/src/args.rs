//! Clap CLI argument and subcommand definitions.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "texspace",
    version,
    about = "TEXSPACE serverless spatial location search engine (Rust + S2 + TXG v4 + MCP)"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) command: Commands,
}

#[derive(Subcommand)]
pub(crate) enum PackMobileMode {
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

pub(crate) fn parse_bbox_arg(raw: &str) -> Result<(f64, f64, f64, f64)> {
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
pub(crate) enum Commands {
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

        /// Wikidata CC0 landmarks, prominence & multilingual alias TSV file(s)
        #[arg(long)]
        wikidata: Vec<PathBuf>,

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

        /// Optional Wikidata CC0 landmarks, prominence & multilingual alias TSV
        #[arg(long)]
        wikidata_tsv: Option<PathBuf>,

        /// Also ingest each shard's own cached `staging/<shard>/places.tsv` in parallel
        #[arg(long)]
        staging_places: bool,

        /// Also ingest each shard's own cached `staging/<shard>/postcodes.tsv` in parallel
        #[arg(long)]
        staging_postcodes: bool,

        /// Prune legacy raw GeoNames (`gn:*`) entities and orphan attributes before enriching
        #[arg(long)]
        prune_geonames: bool,

        /// Prune previously ingested Wikidata (`wd:*`) entities and orphan attributes before re-enriching
        #[arg(long)]
        prune_wikidata: bool,

        /// Optional comma-separated subset of shard IDs to enrich (default: all shards)
        #[arg(long)]
        shards: Option<String>,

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

        /// Optional output TSV path for authoritative OSM civic & commercial POIs
        #[arg(long)]
        poi_out: Option<PathBuf>,
    },

    /// Download pre-built regional/planet TXG v4 shards (default), legacy SQLite shards (`--sqlite`), or compact mobile packs (`--mobile`) from Cloudflare R2 CDN.
    Pull {
        /// Preset (`us_ca`, `us_ny`, `us_hi`, `ca`, `gb`, `us`, `eu`, `apac`, `americas`, `planet`),
        /// comma-separated shard IDs (e.g. `us_ca,gb_lon,jp_kanto`), or with `--mobile`:
        /// comma-separated mobile pack IDs (e.g. `world_base,sf_bay,london` or `all`)
        target: Option<String>,

        /// Output index directory (writes `<out>/shards/<id>.txg` + `router.txg` + `tz.txg` by default, SQLite with `--sqlite`, or `<out>/<pack>.db` with `--mobile`)
        #[arg(long, short = 'o', default_value = "data/texspace")]
        out: PathBuf,

        /// Download cloud-native TXG v4 archives (default; flag retained for explicitness/scripts)
        #[arg(long, conflicts_with_all = ["sqlite", "mobile"])]
        txg: bool,

        /// Download legacy SQLite shards (`core.db` + `router.db`) instead of TXG v4 archives
        #[arg(long, conflicts_with_all = ["txg", "mobile"])]
        sqlite: bool,

        /// Download ultra-compact mobile offline packs (`world_base` + city/metro packs) instead of TXG v4 shards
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

        /// Rebuild only `router.txg` against existing `shards/*.txg` files (fast ~10s refresh)
        #[arg(long)]
        router_only: bool,

        /// TXG archive format version (`v4`: `TXGR\x04`/`TXGS\x04` with `HOT_PLACES`, `ADMIN_TRIGRAM`, partitioned `MACRO_POLY`, 5-slot parents, category-tagged `POIS`, ranged parcels, and `RGEO`)
        #[arg(long, default_value = "v4")]
        format: String,

        /// Block compression codec (`deflate` for CDN/browser, `lz4` for local NVMe `mmap`, `none` for uncompressed)
        #[arg(long, default_value = "deflate")]
        codec: String,

        /// Parallel worker threads
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },

    /// Losslessly repack an existing TXG v4 file or directory (`router.txg` + `shards/*.txg`) to a different compression codec (`lz4`, `deflate`, `none`).
    RepackTxg {
        /// Source `.txg` file or TXG directory containing `router.txg` + `shards/*.txg`
        #[arg(long, short = 'i')]
        input: PathBuf,

        /// Destination `.txg` file or TXG directory
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Target block compression codec (`lz4`, `deflate`, `none`)
        #[arg(long, default_value = "lz4")]
        codec: String,

        /// Parallel worker threads
        #[arg(long, short = 'j', default_value_t = 4)]
        jobs: usize,
    },

    /// Pack a SQLite offline timezone database (`tz.db`) into a static HTTP-Range `tz.txg` archive.
    PackTzTxg {
        /// Source SQLite timezone database (`data/global/tz.db`)
        #[arg(long)]
        from: PathBuf,

        /// Output path for `tz.txg` (e.g. `data/txg_planet_v4/tz.txg`)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Pack any GeoJSON / `.geojsonl` polygon dataset (Census tracts, FEMA flood zones, districts,
    /// delivery territories) into a static HTTP-Range `TXGL` spatial-join archive ("PMTiles for PIP").
    PackLayer {
        /// Input GeoJSON `FeatureCollection` or `.geojsonl` file of `Polygon` / `MultiPolygon` features
        #[arg(long, short = 'i')]
        input: PathBuf,

        /// Layer identifier stored in archive root (e.g. `us_states`, `fema_flood`, `census_tracts`)
        #[arg(long)]
        name: String,

        /// Optional human-readable layer description
        #[arg(long, default_value = "")]
        description: String,

        /// Optional JSON property key to use as feature ID (defaults to `id` / `GEOID` / `code` / `name`)
        #[arg(long)]
        id_prop: Option<String>,

        /// Optional Douglas-Peucker simplification tolerance in degrees (e.g. `0.0005` ≈ 55m)
        #[arg(long)]
        simplify: Option<f64>,

        /// Output static `.txg` file path (e.g. `layers/us_states.txg`)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Pack a CSV, TSV, or GeoJSON list of private sites (stores, warehouses, EV chargers, hubs)
    /// into a static HTTP-Range `TXGO` overlay archive that fuses into serverless search & nearby.
    PackOverlay {
        /// Input CSV, TSV, GeoJSON `FeatureCollection`, or `.geojsonl` file of sites
        #[arg(long, short = 'i')]
        input: PathBuf,

        /// Overlay identifier (e.g. `acme_stores`, `ev_chargers`)
        #[arg(long)]
        name: String,

        /// Optional human-readable overlay description
        #[arg(long, default_value = "")]
        description: String,

        /// Output static `.txg` file path (e.g. `overlays/acme_stores.txg`)
        #[arg(long, short = 'o')]
        out: PathBuf,
    },

    /// Query a local directory or remote HTTP/HTTPS `.txg` archive directly via HTTP `Range:` requests (zero server).
    Txg {
        /// Local `.txg` directory/file or remote `http(s)://` base URL (e.g. `data/txg_planet_v4` or `https://shards.texspace.dev/txg/v4`)
        #[arg(long)]
        txg: String,

        /// Mode: `search`, `verify`, `autocomplete`, `reverse`, `timezone`, `layer`, `enrich`, or `nearby`
        #[arg(long, default_value = "search")]
        mode: String,

        /// Query or prefix text (for `search`, `verify`, `autocomplete`, or relational `nearby`)
        query: Option<String>,

        /// Latitude (for `reverse`, `timezone`, `layer`, `enrich`, or coordinate `nearby`)
        #[arg(long, allow_hyphen_values = true)]
        lat: Option<f64>,

        /// Longitude (for `reverse`, `timezone`, `layer`, `enrich`, or coordinate `nearby`)
        #[arg(long, allow_hyphen_values = true)]
        lon: Option<f64>,

        /// Optional proximity focus latitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lat: Option<f64>,

        /// Optional proximity focus longitude
        #[arg(long, allow_hyphen_values = true)]
        focus_lon: Option<f64>,

        /// Search radius in meters for `--mode nearby` (default `2000`)
        #[arg(long, default_value_t = 2000.0)]
        radius: f64,

        /// Optional category filter for `--mode nearby` (e.g. `station`, `warehouse`, `park`)
        #[arg(long)]
        category: Option<String>,

        /// Static `TXGL` polygon layer path(s) or URL(s) for `--mode enrich` (repeatable or comma-separated)
        #[arg(long)]
        layers: Vec<String>,

        /// Static `TXGO` private overlay path(s) or URL(s) fused into `search`, `autocomplete`, `reverse`, `nearby`
        #[arg(long)]
        overlays: Vec<String>,

        /// Include spatial grid encodings (S2/H3/Geohash/Plus Code) in `--mode enrich`
        #[arg(long)]
        spatial: bool,

        /// Include GeoJSON polygon geometry in `--mode layer` / `--mode enrich`
        #[arg(long)]
        geometry: bool,

        /// Skip reverse geocoding in `--mode enrich`
        #[arg(long)]
        no_reverse: bool,

        /// Skip timezone lookup in `--mode enrich`
        #[arg(long)]
        no_timezone: bool,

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
