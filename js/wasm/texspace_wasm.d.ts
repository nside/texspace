/* tslint:disable */
/* eslint-disable */

/**
 * JavaScript / TypeScript WebAssembly handle for offline browser geocoding.
 */
export class TexspaceWasm {
    private constructor();
    free(): void;
    [Symbol.dispose](): void;
    /**
     * Incremental typeahead autocomplete with UTF-8 `highlights` spans and `components`.
     */
    autocompleteJson(prefix: string, limit: number, focus_lat?: number | null, focus_lon?: number | null): string;
    /**
     * Load an uncompressed `.txw` browser pack.
     */
    static fromBytes(bytes: Uint8Array | number[]): TexspaceWasm;
    /**
     * Load a compressed `.txw.zst` browser pack directly in memory (pure-Rust `ruzstd`).
     */
    static fromZstdBytes(bytes: Uint8Array | number[]): TexspaceWasm;
    /**
     * Offline reverse geocoding (`(lat, lon)` -> nearest rooftop/street/POI).
     */
    reverseJson(lat: number, lon: number, limit: number): string;
    /**
     * Forward geocode an address, street, POI, or coordinate offline; returns JSON string.
     */
    searchJson(query: string, limit: number, focus_lat?: number | null, focus_lon?: number | null): string;
    /**
     * Return pack metadata & entity/rooftop counts as JSON.
     */
    statsJson(): string;
    /**
     * Offline address verification & standardization.
     */
    verifyJson(query: string): string;
}

/**
 * Sans-I/O HTTP-Range client for cloud-native `.txg` v2/v3 archives (`router.txg` + 128 `shards/*.txg`).
 *
 * Works in Browsers, Cloudflare Workers, Deno, Bun, and Node.js with zero backend servers:
 * call `beginQuery()`, loop `step*Json()` -> `Promise.all(fetch Range)` -> `provideRange(...)`
 * -> `finishRound()` until `{"done": true, "result": ...}`.
 */
export class TxgClient {
    private constructor();
    free(): void;
    [Symbol.dispose](): void;
    /**
     * Register a static HTTP-Range `TXGO` private overlay archive path or absolute URL.
     */
    addOverlayPath(path: string): void;
    /**
     * Reset per-query telemetry counters before starting a new query loop.
     */
    beginQuery(): void;
    /**
     * Lifetime cache telemetry (`cached_blocks`, `total_bytes_fetched`, `total_range_requests`, `total_cache_hits`).
     */
    cacheStatsJson(): string;
    /**
     * Clear all registered static `TXGO` overlay paths.
     */
    clearOverlayPaths(): void;
    /**
     * Mark one parallel `Promise.all` fetch round complete (increments `rtt_rounds`).
     */
    finishRound(): void;
    /**
     * Mount a GeoJSON `FeatureCollection` or `.geojsonl` string directly in RAM (0 CLI, 0 RTTs).
     */
    mountGeoJson(name: string, geojson_str: string): number;
    /**
     * Mount an ephemeral in-memory array of private site objects (JSON array of `OverlaySiteInput`).
     */
    mountOverlayJson(name: string, sites_json: string): number;
    /**
     * Supply fetched bytes for one `RangeReq` emitted by `step*Json()`.
     */
    provideRange(path: string, offset: number, len: number, clamp_eof: boolean, bytes: Uint8Array | number[]): void;
    /**
     * Create a global multi-shard TXG client anchored at `router.txg`.
     */
    static routed(router_path: string): TxgClient;
    /**
     * Create a standalone single-shard TXG client (e.g. `us_ca.txg`).
     */
    static singleShard(shard_path: string): TxgClient;
    /**
     * Advance a Sans-I/O checkout autocomplete step.
     */
    stepAutocompleteJson(prefix: string, limit: number, focus_lat: number, focus_lon: number): string;
    /**
     * Advance a unified parallel Sans-I/O spatial enrichment step (`reverse` + `timezone` +
     * `spatial` + arbitrary static `TXGL` polygon `layers`).
     */
    stepEnrichJson(lat: number, lon: number, spec_json: string): string;
    /**
     * Advance a Sans-I/O serverless point-in-polygon lookup against any static `TXGL` archive.
     */
    stepLayerLookupJson(layer_path: string, lat: number, lon: number, include_geometry: boolean, max_matches: number): string;
    /**
     * Advance a Sans-I/O serverless nearby or relational spatial search step across planet
     * shards and mounted private overlays (`TXGO` + in-memory mounts).
     */
    stepNearbyJson(req_json: string): string;
    /**
     * Pre-warm `router.txg` root (and optionally the enclosing regional shard root + macro admin
     * polygons when finite `lat`/`lon` are passed; pass `NaN` to prefetch the planet router only).
     */
    stepPrefetchJson(lat: number, lon: number): string;
    /**
     * Advance a Sans-I/O reverse geocoding step.
     */
    stepReverseJson(lat: number, lon: number, limit: number): string;
    /**
     * Advance a Sans-I/O forward search step (automatically reuses a stateful `SearchSession`
     * across `NeedRanges` wakeups to eliminate `O(R²)` stage re-execution!).
     * Pass `NaN` for `focus_lat`/`focus_lon` when unfocused.
     */
    stepSearchJson(query: string, limit: number, focus_lat: number, focus_lon: number): string;
    /**
     * Advance a Sans-I/O structured geocoding step (JSON-serialized `TxgStructuredQuery`).
     */
    stepStructuredJson(query_json: string, limit: number, focus_lat: number, focus_lon: number): string;
    /**
     * Advance a Sans-I/O serverless IANA timezone lookup against a static `tz.txg` archive.
     * Pass `unix_ts` as Unix epoch seconds (e.g. `Math.floor(Date.now() / 1000)`).
     */
    stepTimezoneJson(tz_path: string, lat: number, lon: number, unix_ts: number): string;
    /**
     * Advance a Sans-I/O address verification step.
     */
    stepVerifyJson(query: string, focus_lat: number, focus_lon: number): string;
    /**
     * Unmount an in-memory overlay (or remove a static `TXGO` overlay path) by name.
     */
    unmountOverlay(name: string): boolean;
}

/**
 * Encode any WGS84 `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles, Quadkey,
 * DMS, WKT, and `geo:` URI with zero network or index I/O.
 */
export function encodeSpatialJson(lat: number, lon: number): string;

/**
 * Parse any supported direct spatial/GIS input (`s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, Plus Code,
 * DMS/DDM, WKT, `geo:` URI, map URL, or decimal coords) with zero network or index I/O.
 */
export function parseDirectLocationJson(query: string): string;

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly __wbg_texspacewasm_free: (a: number, b: number) => void;
    readonly __wbg_txgclient_free: (a: number, b: number) => void;
    readonly encodeSpatialJson: (a: number, b: number) => [number, number];
    readonly parseDirectLocationJson: (a: number, b: number) => [number, number];
    readonly texspacewasm_autocompleteJson: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) => [number, number];
    readonly texspacewasm_fromBytes: (a: number, b: number) => [number, number, number];
    readonly texspacewasm_fromZstdBytes: (a: number, b: number) => [number, number, number];
    readonly texspacewasm_reverseJson: (a: number, b: number, c: number, d: number) => [number, number];
    readonly texspacewasm_searchJson: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) => [number, number];
    readonly texspacewasm_statsJson: (a: number) => [number, number];
    readonly texspacewasm_verifyJson: (a: number, b: number, c: number) => [number, number];
    readonly txgclient_addOverlayPath: (a: number, b: number, c: number) => void;
    readonly txgclient_beginQuery: (a: number) => void;
    readonly txgclient_cacheStatsJson: (a: number) => [number, number];
    readonly txgclient_clearOverlayPaths: (a: number) => void;
    readonly txgclient_finishRound: (a: number) => void;
    readonly txgclient_mountGeoJson: (a: number, b: number, c: number, d: number, e: number) => [number, number, number];
    readonly txgclient_mountOverlayJson: (a: number, b: number, c: number, d: number, e: number) => [number, number, number];
    readonly txgclient_provideRange: (a: number, b: number, c: number, d: number, e: number, f: number, g: number, h: number) => void;
    readonly txgclient_routed: (a: number, b: number) => number;
    readonly txgclient_singleShard: (a: number, b: number) => number;
    readonly txgclient_stepAutocompleteJson: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly txgclient_stepEnrichJson: (a: number, b: number, c: number, d: number, e: number) => [number, number];
    readonly txgclient_stepLayerLookupJson: (a: number, b: number, c: number, d: number, e: number, f: number, g: number) => [number, number];
    readonly txgclient_stepNearbyJson: (a: number, b: number, c: number) => [number, number];
    readonly txgclient_stepPrefetchJson: (a: number, b: number, c: number) => [number, number];
    readonly txgclient_stepReverseJson: (a: number, b: number, c: number, d: number) => [number, number];
    readonly txgclient_stepSearchJson: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly txgclient_stepStructuredJson: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly txgclient_stepTimezoneJson: (a: number, b: number, c: number, d: number, e: number, f: number) => [number, number];
    readonly txgclient_stepVerifyJson: (a: number, b: number, c: number, d: number, e: number) => [number, number];
    readonly txgclient_unmountOverlay: (a: number, b: number, c: number) => number;
    readonly __wbindgen_externrefs: WebAssembly.Table;
    readonly __wbindgen_free: (a: number, b: number, c: number) => void;
    readonly __wbindgen_malloc: (a: number, b: number) => number;
    readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
    readonly __externref_table_dealloc: (a: number) => void;
    readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
