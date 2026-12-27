/** Byte-range telemetry reported on every TXG query. */
export interface RangeStats {
  rtt_rounds: number;
  range_requests: number;
  cache_hits: number;
  bytes_fetched: number;
}

/** Structured postal address components. */
export interface TxgComponents {
  housenumber?: string;
  street?: string;
  unit?: string;
  neighbourhood?: string;
  locality?: string;
  county?: string;
  region?: string;
  postcode?: string;
  country?: string;
  /** ISO 3166-1 alpha-2 country code (e.g. `"US"`, `"DE"`, `"JP"`). */
  country_code?: string;
}

/** A forward-search or autocomplete geocoding hit. */
export interface TxgHit {
  label: string;
  name: string;
  lat: number;
  lon: number;
  layer: string;
  match_level: string;
  confidence: number;
  score: number;
  shard_id: string;
  housenumber?: string;
  unit?: string;
  apn?: string;
  postcode?: string;
  /** UTF-8 character offset `[start, end]` highlight spans (autocomplete). */
  highlights?: [number, number][];
  matched_tokens?: string[];
  conflicting_tokens?: string[];
  components?: TxgComponents;
  /** Optional bounding box `[min_lat, min_lon, max_lat, max_lon]` for region/cell framing (`fitBounds`). */
  bbox?: [number, number, number, number];
  /** Optional closed GeoJSON polygon ring `[[lon, lat], ...]` for spatial cell/tile overlays. */
  polygon?: [number, number][];
  /** Optional GeoJSON `Polygon` or `MultiPolygon` boundary for regions, cities, postcodes, or spatial cells. */
  geometry?: { type: "Polygon" | "MultiPolygon"; coordinates: unknown };
  /** Optional suggested map zoom level. */
  zoom?: number;
  /** Optional custom JSON properties attached to private overlay hits (`TXGO` / `mountGeoJSON`). */
  properties?: Record<string, unknown>;
}

export interface TxgStructuredQuery {
  housenumber?: string;
  street?: string;
  unit?: string;
  neighbourhood?: string;
  locality?: string;
  county?: string;
  region?: string;
  postcode?: string;
  country?: string;
}

export interface TxgStructuredHit extends TxgHit {
  field_matches?: string[];
  field_conflicts?: string[];
}

export interface TxgStructuredResponse {
  query: TxgStructuredQuery;
  composed_query: string;
  count: number;
  results: TxgStructuredHit[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface TxgTimezoneResponse {
  tzid: string;
  abbreviation: string;
  utc_offset_secs: number;
  raw_offset_secs: number;
  dst_offset_secs: number;
  utc_offset: string;
  is_dst: boolean;
  local_time: string;
  timestamp: number;
  lat: number;
  lon: number;
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface SpatialEncoding {
  lat: number;
  lon: number;
  s2_l10: string;
  s2_l13: string;
  s2_l16: string;
  s2_l13_hex: string;
  s2_l13_u64: string;
  h3_r5: string;
  h3_r7: string;
  h3_r9: string;
  geohash_6: string;
  geohash_8: string;
  plus_code: string;
  tile_z12: string;
  tile_z14: string;
  tile_z16: string;
  quadkey_12: string;
  dms: string;
  wkt: string;
  geo_uri: string;
}

export interface DirectLocation {
  lat: number;
  lon: number;
  kind: string;
  label: string;
  bbox?: [number, number, number, number];
  polygon?: [number, number][];
  zoom?: number;
}

export interface BatchOptions extends SearchOptions {
  includeSpatial?: boolean;
  includeTimezone?: boolean;
  tzPath?: string;
  signal?: AbortSignal;
  onProgress?: (progress: {
    index: number;
    completed: number;
    total: number;
    matched: number;
    query: string;
    hit: (TxgHit & { spatial?: SpatialEncoding; timezone?: TxgTimezoneResponse }) | null;
    elapsed_ms: number;
  }) => void;
}

export interface BatchResponse {
  total: number;
  completed: number;
  matched: number;
  elapsed_ms: number;
  range_stats: {
    range_requests: number;
    bytes_fetched: number;
    cache_hits: number;
  };
  results: Array<{
    index: number;
    query: string;
    hit: (TxgHit & { spatial?: SpatialEncoding; timezone?: TxgTimezoneResponse }) | null;
  }>;
}

export interface TxgSearchResponse {
  query: string;
  count: number;
  results: TxgHit[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface TxgVerifyResponse {
  query: string;
  verified: boolean;
  deliverable: boolean;
  status:
    | "verified_parcel"
    | "verified_rooftop"
    | "verified_interpolated"
    | "street_only"
    | "postcode_only"
    | "locality_only"
    | "unverified";
  precision: string;
  confidence: number;
  label?: string;
  lat?: number;
  lon?: number;
  apn?: string;
  components: TxgComponents;
  formatted_lines: string[];
  corrections: string[];
  conflicting_tokens: string[];
  alternatives: TxgHit[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface TxgReverseHit {
  label: string;
  name: string;
  lat: number;
  lon: number;
  layer: string;
  match_level: string;
  distance_m: number;
  confidence: number;
  shard_id: string;
  housenumber?: string;
  apn?: string;
  components: TxgComponents;
  /** Optional custom JSON properties attached to private overlay hits (`TXGO` / `mountGeoJSON`). */
  properties?: Record<string, unknown>;
}

export interface TxgReverseResponse {
  lat: number;
  lon: number;
  count: number;
  results: TxgReverseHit[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface TxgLayerMatch {
  id: string;
  properties: Record<string, unknown>;
  /** `[min_lat, min_lon, max_lat, max_lon]` */
  bbox: [number, number, number, number];
  geometry?: { type: "Polygon" | "MultiPolygon"; coordinates: unknown };
}

export interface TxgLayerResponse {
  layer: string;
  description?: string;
  lat: number;
  lon: number;
  count: number;
  matches: TxgLayerMatch[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface EnrichOptions {
  /** Include reverse geocode hit (default: `true`). */
  reverse?: boolean;
  /** Include IANA timezone lookup from `tz.txg` (default: `true`). */
  timezone?: boolean;
  /** Include spatial grid encodings (S2/H3/Geohash/Plus Code/tiles) (default: `false`). */
  spatial?: boolean;
  /** Custom `tz.txg` relative path or URL. */
  tzPath?: string;
  /** Unix epoch seconds for timezone DST evaluation (defaults to now). */
  timestamp?: number;
  /** Static `TXGL` polygon layer paths or absolute URLs to join in parallel. */
  layers?: string[];
  /** Include compact GeoJSON polygon geometries on matched layer features (default: `false`). */
  includeGeometry?: boolean;
}

export interface TxgEnrichResponse {
  lat: number;
  lon: number;
  reverse?: TxgReverseHit;
  timezone?: TxgTimezoneResponse;
  spatial?: SpatialEncoding;
  layers?: Record<string, TxgLayerMatch[]>;
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface OverlaySiteInput {
  id?: string;
  name: string;
  category?: string;
  address?: string;
  lat: number;
  lon: number;
  properties?: Record<string, unknown>;
}

export interface NearbyOptions {
  query?: string;
  category?: string;
  lat?: number;
  lon?: number;
  /** Search radius in meters (default: `2000`, clamped to `[50, 50000]`). */
  radius_m?: number;
  radiusM?: number;
  radius?: number;
  limit?: number;
  includePlanet?: boolean;
  includeOverlays?: boolean;
  focus?: [number, number];
}

export interface TxgNearbyHit {
  label: string;
  name: string;
  lat: number;
  lon: number;
  layer: string;
  category?: string;
  distance_m: number;
  bearing_deg: number;
  shard_id: string;
  id?: string;
  properties?: Record<string, unknown>;
}

export interface TxgNearbyResponse {
  anchor_lat: number;
  anchor_lon: number;
  anchor_label?: string;
  radius_m: number;
  filter?: string;
  count: number;
  results: TxgNearbyHit[];
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface TxgPrefetchResponse {
  router_loaded: boolean;
  shard_id?: string;
  shard_path?: string;
  macro_admins_loaded: number;
  range_stats: RangeStats;
  elapsed_ms?: number;
}

export interface CacheStats {
  cached_blocks: number;
  total_bytes_fetched: number;
  total_range_requests: number;
  total_cache_hits: number;
}

/** A single byte-range read requested by the Sans-I/O TXG engine. */
export interface RangeRequest {
  path: string;
  offset: number;
  len: number;
  clamp_eof: boolean;
}

/** Custom transport for reading byte ranges (HTTP fetch, R2 binding, S3 SDK, Node fs, etc.). */
export type RangeTransport = (req: RangeRequest) => Promise<Uint8Array>;

export interface OpenOptions {
  /** Custom `fetch` implementation (defaults to `globalThis.fetch`). */
  fetch?: typeof globalThis.fetch;
  /** Extra HTTP headers for archive-origin requests. Cross-origin sidecars omit them. */
  headers?: Record<string, string>;
  /** Use ?r=start-end slices. Defaults to true only for public Texspace CDN reads without extra headers. */
  queryRange?: boolean;
  /** Resolve manifest.json once per client. Enabled automatically on the public v4 archive. */
  releaseManifest?: boolean;
  /** Custom byte-range transport (overrides `fetch` and `baseUrl` networking). */
  transport?: RangeTransport;
  /** Maximum concurrent in-flight HTTP Range `fetch` calls per transport (default: `16`). */
  maxConcurrent?: number;
  /** Router filename relative to `baseUrl` (default: `"router.txg"`). */
  routerPath?: string;
  /** Pre-compiled `WebAssembly.Module`, URL, or `Uint8Array` for `texspace_wasm_bg.wasm` (useful in Cloudflare Workers or Node). */
  wasm?: WebAssembly.Module | URL | string | ArrayBuffer | Uint8Array;
  /** Optional Cloudflare `cf` fetch init options (e.g. `{ cacheEverything: true, cacheTtl: 86400 }`). */
  cf?: Record<string, unknown>;
  /**
   * Persistent browser / Edge Cache API caching for immutable `.txg` byte ranges.
   * Defaults to "auto" for public ranges. Requests with custom headers, query strings
   * or custom fetch implementations bypass shared storage.
   * Pass `false` to disable, or a custom cache namespace string.
   */
  cache?: "auto" | boolean | string;
  /** Optional static `TXGO` private overlay archive paths or absolute URLs mounted at open time. */
  overlays?: string[];
}

export interface WarmSearchItem {
  type?: "search" | "verify" | "autocomplete";
  query: string;
  limit?: number;
  focus?: [number, number];
}

export interface WarmReverseItem {
  type: "reverse";
  lat: number;
  lon: number;
  limit?: number;
}

export interface WarmTimezoneItem {
  type: "timezone";
  lat: number;
  lon: number;
  tzPath?: string;
  timestamp?: number;
}

export interface WarmLayerItem {
  type: "layer";
  layerPath: string;
  lat: number;
  lon: number;
  includeGeometry?: boolean;
  maxMatches?: number;
}

export interface WarmEnrichItem {
  type: "enrich";
  lat: number;
  lon: number;
  reverse?: boolean;
  timezone?: boolean;
  spatial?: boolean;
  tzPath?: string;
  timestamp?: number;
  layers?: string[];
  includeGeometry?: boolean;
}

export interface WarmNearbyItem extends NearbyOptions {
  type: "nearby";
}

export interface WarmPrefetchItem {
  type: "prefetch";
  lat?: number;
  lon?: number;
}

export type WarmItem =
  | string
  | WarmSearchItem
  | WarmReverseItem
  | WarmTimezoneItem
  | WarmLayerItem
  | WarmEnrichItem
  | WarmNearbyItem
  | WarmPrefetchItem;

export interface WarmOptions {
  /** Optional `AbortSignal` to cancel background warming cleanly. */
  signal?: AbortSignal;
  /** Delay in milliseconds between consecutive warm items (default: `35`). */
  delayMs?: number;
  /** Skip automatic background warming on `navigator.connection.saveData` / 2G links (default: `true`). */
  respectSaveData?: boolean;
}

export interface WarmResponse {
  warmed: number;
  skipped: number;
  elapsed_ms: number;
}

export interface SearchOptions {
  limit?: number;
  /** Optional proximity bias `[lat, lon]`. */
  focus?: [number, number];
}

export interface ReverseOptions {
  limit?: number;
}

/** Create an HTTP `206 Partial Content` Range transport rooted at `baseUrl`. */
export function httpRangeTransport(
  baseUrl: string,
  options?: Pick<OpenOptions, "fetch" | "headers" | "cf" | "queryRange" | "maxConcurrent">
): RangeTransport;

/** Create the same release-aware, cached transport used by Texspace.open(). */
export function createRangeTransport(baseUrl: string, options?: OpenOptions): RangeTransport;

/** Wrap any `RangeTransport` with persistent browser / Edge Cache API storage (`caches.open`). */
export function cachedRangeTransport(
  baseUrl: string,
  inner: RangeTransport,
  cacheName?: string
): RangeTransport;

/** Create a zero-egress Cloudflare Workers R2 bucket binding transport (`env.TXG_BUCKET`). */
export function r2BucketTransport(
  bucket: { get(key: string, options?: { range: { offset: number; length: number } }): Promise<{ size?: number; arrayBuffer(): Promise<ArrayBuffer> } | null> },
  prefix?: string
): RangeTransport;

/**
 * Serverless planet-scale or single-shard geocoder backed by static `.txg` archives
 * over HTTP `206 Partial Content` Range requests (pure-Rust WebAssembly, zero backend servers).
 */
export class Texspace {
  /** Open a routed multi-shard archive (e.g. `"https://shards.texspace.dev/txg/v4"`). */
  static open(baseUrl: string, options?: OpenOptions): Promise<Texspace>;

  /** Open a standalone single `.txg` shard (e.g. `"https://shards.texspace.dev/txg/v4/shards/us_ca.txg"`). */
  static openShard(shardUrl: string, options?: OpenOptions): Promise<Texspace>;

  /** Forward address, street, postcode, POI, coordinate, or Plus Code search. */
  search(query: string, options?: SearchOptions): Promise<TxgSearchResponse>;

  /** Address verification, deliverability grading, structured components & formatted postal lines. */
  verify(query: string, options?: Pick<SearchOptions, "focus">): Promise<TxgVerifyResponse>;

  /** Checkout typeahead autocomplete with UTF-8 `highlights` spans and `components`. */
  autocomplete(prefix: string, options?: SearchOptions): Promise<TxgSearchResponse>;

  /** Reverse geocode `(lat, lon)` to nearest rooftop/parcel/POI/street + boundary-respecting hierarchy. */
  reverse(lat: number, lon: number, options?: ReverseOptions): Promise<TxgReverseResponse>;

  /** Structured field geocoding with per-field concordance scoring & conflict detection. */
  structured(query: TxgStructuredQuery, options?: SearchOptions): Promise<TxgStructuredResponse>;

  /** Serverless IANA timezone lookup against static `tz.txg`. */
  timezone(lat: number, lon: number, options?: { tzPath?: string; timestamp?: number }): Promise<TxgTimezoneResponse>;

  /** Serverless point-in-polygon lookup against any static `TXGL` polygon archive ("PMTiles for PIP"). */
  lookupLayer(
    layerPath: string,
    lat: number,
    lon: number,
    options?: { includeGeometry?: boolean; maxMatches?: number; limit?: number }
  ): Promise<TxgLayerResponse>;

  /** Unified parallel spatial enrichment: reverse + timezone + spatial grid IDs + arbitrary static `TXGL` layers. */
  enrich(lat: number, lon: number, options?: EnrichOptions): Promise<TxgEnrichResponse>;

  /** Register a static HTTP-Range `TXGO` private overlay archive path or absolute URL. */
  addOverlay(overlayPath: string): void;

  /** Clear all registered static `TXGO` overlay paths. */
  clearOverlays(): void;

  /** Mount an ephemeral array of private site objects directly into WASM RAM (0 CLI, 0 RTTs). */
  mountOverlay(name: string, sites: OverlaySiteInput[] | string): number;

  /** Mount a GeoJSON `FeatureCollection` directly into WASM RAM (0 CLI, 0 RTTs). */
  mountGeoJSON(name: string, geojson: Record<string, unknown> | string): number;

  /** Unmount an in-memory overlay or remove a static `TXGO` overlay path by name. */
  unmountOverlay(name: string): boolean;

  /** Serverless coordinate or relational nearby search across planet shards and mounted overlays. */
  nearby(queryOrOpts: string | NearbyOptions, options?: NearbyOptions): Promise<TxgNearbyResponse>;

  /** Encode `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles, Quadkey, DMS, WKT, and `geo:` URI. */
  encodeSpatial(lat: number, lon: number): SpatialEncoding;

  /** Parse any direct spatial/GIS input (`s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, Plus Code, DMS, WKT, `geo:`, map URL). */
  parseDirect(query: string): DirectLocation | null;

  /** Client-side serverless batch geocoder (zero rows uploaded; shares warm TXG block cache). */
  batch(queries: Array<string | { query: string }>, options?: BatchOptions): Promise<BatchResponse>;

  /** Pre-warm `router.txg` root (and optionally the enclosing regional shard + macro admin block for `lat, lon`). */
  prefetch(lat?: number, lon?: number): Promise<TxgPrefetchResponse>;

  /**
   * Non-blocking background pre-warmer for sample queries, reverse points, or `tz.txg`.
   * Shares transport cache (in-flight coalescing + LRU memory + `caches.open`) and yields to interactive queries.
   */
  warm(items: WarmItem[], options?: WarmOptions): Promise<WarmResponse>;

  /** Inspect in-memory WASM block cache hits and total wire bytes transferred. */
  cacheStats(): CacheStats;

  /** Free underlying WebAssembly memory when done. */
  free(): void;
}

/**
 * 100% offline, zero-network city-pack geocoder backed by `.txw` / `.txw.zst` bundles.
 */
export class TexspaceOffline {
  /** Load a compressed `.txw.zst` city pack (e.g. `sf_city.txw.zst`, `949 KB`) into browser/Node memory. */
  static fromZstdUrl(url: string, options?: Pick<OpenOptions, "fetch" | "wasm">): Promise<TexspaceOffline>;
  static fromZstdBytes(bytes: Uint8Array, options?: Pick<OpenOptions, "wasm">): Promise<TexspaceOffline>;

  stats(): Record<string, unknown>;
  search(query: string, limit?: number): Record<string, unknown>;
  autocomplete(prefix: string, limit?: number): Record<string, unknown>;
  reverse(lat: number, lon: number, limit?: number): Record<string, unknown>;
  verify(query: string): Record<string, unknown>;
  free(): void;
}
