/* @ts-self-types="./texspace_wasm.d.ts" */

/**
 * JavaScript / TypeScript WebAssembly handle for offline browser geocoding.
 */
export class TexspaceWasm {
    static __wrap(ptr) {
        const obj = Object.create(TexspaceWasm.prototype);
        obj.__wbg_ptr = ptr;
        TexspaceWasmFinalization.register(obj, obj.__wbg_ptr, obj);
        return obj;
    }
    __destroy_into_raw() {
        const ptr = this.__wbg_ptr;
        this.__wbg_ptr = 0;
        TexspaceWasmFinalization.unregister(this);
        return ptr;
    }
    free() {
        const ptr = this.__destroy_into_raw();
        wasm.__wbg_texspacewasm_free(ptr, 0);
    }
    /**
     * Incremental typeahead autocomplete with UTF-8 `highlights` spans and `components`.
     * @param {string} prefix
     * @param {number} limit
     * @param {number | null} [focus_lat]
     * @param {number | null} [focus_lon]
     * @returns {string}
     */
    autocompleteJson(prefix, limit, focus_lat, focus_lon) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +limit;
            const val3 = +(isLikeNone(focus_lat) ? 0 : focus_lat);
            const val4 = +(isLikeNone(focus_lon) ? 0 : focus_lon);
            const ptr0 = passStringToWasm0(prefix, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.texspacewasm_autocompleteJson(this.__wbg_ptr, ptr0, len0, val2, !isLikeNone(focus_lat), val3, !isLikeNone(focus_lon), val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Load an uncompressed `.txw` browser pack.
     * @param {Uint8Array | number[]} bytes
     * @returns {TexspaceWasm}
     */
    static fromBytes(bytes) {
        const ptr0 = passArray8ToWasm0(bytes, wasm.__wbindgen_malloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.texspacewasm_fromBytes(ptr0, len0);
        if (ret[2]) {
            throw takeFromExternrefTable0(ret[1]);
        }
        return TexspaceWasm.__wrap(ret[0]);
    }
    /**
     * Load a compressed `.txw.zst` browser pack directly in memory (pure-Rust `ruzstd`).
     * @param {Uint8Array | number[]} bytes
     * @returns {TexspaceWasm}
     */
    static fromZstdBytes(bytes) {
        const ptr0 = passArray8ToWasm0(bytes, wasm.__wbindgen_malloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.texspacewasm_fromZstdBytes(ptr0, len0);
        if (ret[2]) {
            throw takeFromExternrefTable0(ret[1]);
        }
        return TexspaceWasm.__wrap(ret[0]);
    }
    /**
     * Offline reverse geocoding (`(lat, lon)` -> nearest rooftop/street/POI).
     * @param {number} lat
     * @param {number} lon
     * @param {number} limit
     * @returns {string}
     */
    reverseJson(lat, lon, limit) {
        let deferred1_0;
        let deferred1_1;
        try {
            const ret = wasm.texspacewasm_reverseJson(this.__wbg_ptr, lat, lon, limit);
            deferred1_0 = ret[0];
            deferred1_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
        }
    }
    /**
     * Forward geocode an address, street, POI, or coordinate offline; returns JSON string.
     * @param {string} query
     * @param {number} limit
     * @param {number | null} [focus_lat]
     * @param {number | null} [focus_lon]
     * @returns {string}
     */
    searchJson(query, limit, focus_lat, focus_lon) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +limit;
            const val3 = +(isLikeNone(focus_lat) ? 0 : focus_lat);
            const val4 = +(isLikeNone(focus_lon) ? 0 : focus_lon);
            const ptr0 = passStringToWasm0(query, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.texspacewasm_searchJson(this.__wbg_ptr, ptr0, len0, val2, !isLikeNone(focus_lat), val3, !isLikeNone(focus_lon), val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Return pack metadata & entity/rooftop counts as JSON.
     * @returns {string}
     */
    statsJson() {
        let deferred1_0;
        let deferred1_1;
        try {
            const ret = wasm.texspacewasm_statsJson(this.__wbg_ptr);
            deferred1_0 = ret[0];
            deferred1_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
        }
    }
    /**
     * Offline address verification & standardization.
     * @param {string} query
     * @returns {string}
     */
    verifyJson(query) {
        let deferred2_0;
        let deferred2_1;
        try {
            const ptr0 = passStringToWasm0(query, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.texspacewasm_verifyJson(this.__wbg_ptr, ptr0, len0);
            deferred2_0 = ret[0];
            deferred2_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred2_0, deferred2_1, 1);
        }
    }
}
if (Symbol.dispose) TexspaceWasm.prototype[Symbol.dispose] = TexspaceWasm.prototype.free;

/**
 * Sans-I/O HTTP-Range client for cloud-native `.txg` v2/v3 archives (`router.txg` + 128 `shards/*.txg`).
 *
 * Works in Browsers, Cloudflare Workers, Deno, Bun, and Node.js with zero backend servers:
 * call `beginQuery()`, loop `step*Json()` -> `Promise.all(fetch Range)` -> `provideRange(...)`
 * -> `finishRound()` until `{"done": true, "result": ...}`.
 */
export class TxgClient {
    static __wrap(ptr) {
        const obj = Object.create(TxgClient.prototype);
        obj.__wbg_ptr = ptr;
        TxgClientFinalization.register(obj, obj.__wbg_ptr, obj);
        return obj;
    }
    __destroy_into_raw() {
        const ptr = this.__wbg_ptr;
        this.__wbg_ptr = 0;
        TxgClientFinalization.unregister(this);
        return ptr;
    }
    free() {
        const ptr = this.__destroy_into_raw();
        wasm.__wbg_txgclient_free(ptr, 0);
    }
    /**
     * Register a static HTTP-Range `TXGO` private overlay archive path or absolute URL.
     * @param {string} path
     */
    addOverlayPath(path) {
        const ptr0 = passStringToWasm0(path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
        const len0 = WASM_VECTOR_LEN;
        wasm.txgclient_addOverlayPath(this.__wbg_ptr, ptr0, len0);
    }
    /**
     * Reset per-query telemetry counters before starting a new query loop.
     */
    beginQuery() {
        wasm.txgclient_beginQuery(this.__wbg_ptr);
    }
    /**
     * Lifetime cache telemetry (`cached_blocks`, `total_bytes_fetched`, `total_range_requests`, `total_cache_hits`).
     * @returns {string}
     */
    cacheStatsJson() {
        let deferred1_0;
        let deferred1_1;
        try {
            const ret = wasm.txgclient_cacheStatsJson(this.__wbg_ptr);
            deferred1_0 = ret[0];
            deferred1_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
        }
    }
    /**
     * Clear all registered static `TXGO` overlay paths.
     */
    clearOverlayPaths() {
        wasm.txgclient_clearOverlayPaths(this.__wbg_ptr);
    }
    /**
     * Mark one parallel `Promise.all` fetch round complete (increments `rtt_rounds`).
     */
    finishRound() {
        wasm.txgclient_finishRound(this.__wbg_ptr);
    }
    /**
     * Mount a GeoJSON `FeatureCollection` or `.geojsonl` string directly in RAM (0 CLI, 0 RTTs).
     * @param {string} name
     * @param {string} geojson_str
     * @returns {number}
     */
    mountGeoJson(name, geojson_str) {
        let ptr0, len0, ptr1, len1;
        try {
            ptr0 = passStringToWasm0(name, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            len0 = WASM_VECTOR_LEN;
            ptr1 = passStringToWasm0(geojson_str, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            len1 = WASM_VECTOR_LEN;
        } catch (e) {
            if (ptr1) { wasm.__wbindgen_free(ptr1, len1 * 1, 1); }
            if (ptr0) { wasm.__wbindgen_free(ptr0, len0 * 1, 1); }
            throw e;
        }
        const ret = wasm.txgclient_mountGeoJson(this.__wbg_ptr, ptr0, len0, ptr1, len1);
        if (ret[2]) {
            throw takeFromExternrefTable0(ret[1]);
        }
        return ret[0] >>> 0;
    }
    /**
     * Mount an ephemeral in-memory array of private site objects (JSON array of `OverlaySiteInput`).
     * @param {string} name
     * @param {string} sites_json
     * @returns {number}
     */
    mountOverlayJson(name, sites_json) {
        let ptr0, len0, ptr1, len1;
        try {
            ptr0 = passStringToWasm0(name, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            len0 = WASM_VECTOR_LEN;
            ptr1 = passStringToWasm0(sites_json, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            len1 = WASM_VECTOR_LEN;
        } catch (e) {
            if (ptr1) { wasm.__wbindgen_free(ptr1, len1 * 1, 1); }
            if (ptr0) { wasm.__wbindgen_free(ptr0, len0 * 1, 1); }
            throw e;
        }
        const ret = wasm.txgclient_mountOverlayJson(this.__wbg_ptr, ptr0, len0, ptr1, len1);
        if (ret[2]) {
            throw takeFromExternrefTable0(ret[1]);
        }
        return ret[0] >>> 0;
    }
    /**
     * Supply fetched bytes for one `RangeReq` emitted by `step*Json()`.
     * @param {string} path
     * @param {number} offset
     * @param {number} len
     * @param {boolean} clamp_eof
     * @param {Uint8Array | number[]} bytes
     */
    provideRange(path, offset, len, clamp_eof, bytes) {
        const val3 = +offset;
        const val4 = +len;
        const val5 = +clamp_eof;
        let ptr0, len0, ptr1, len1;
        try {
            ptr0 = passStringToWasm0(path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            len0 = WASM_VECTOR_LEN;
            ptr1 = passArray8ToWasm0(bytes, wasm.__wbindgen_malloc);
            len1 = WASM_VECTOR_LEN;
        } catch (e) {
            if (ptr1) { wasm.__wbindgen_free(ptr1, len1 * 1, 1); }
            if (ptr0) { wasm.__wbindgen_free(ptr0, len0 * 1, 1); }
            throw e;
        }
        wasm.txgclient_provideRange(this.__wbg_ptr, ptr0, len0, val3, val4, val5, ptr1, len1);
    }
    /**
     * Create a global multi-shard TXG client anchored at `router.txg`.
     * @param {string} router_path
     * @returns {TxgClient}
     */
    static routed(router_path) {
        const ptr0 = passStringToWasm0(router_path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.txgclient_routed(ptr0, len0);
        return TxgClient.__wrap(ret);
    }
    /**
     * Create a standalone single-shard TXG client (e.g. `us_ca.txg`).
     * @param {string} shard_path
     * @returns {TxgClient}
     */
    static singleShard(shard_path) {
        const ptr0 = passStringToWasm0(shard_path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.txgclient_singleShard(ptr0, len0);
        return TxgClient.__wrap(ret);
    }
    /**
     * Advance a Sans-I/O checkout autocomplete step.
     * @param {string} prefix
     * @param {number} limit
     * @param {number} focus_lat
     * @param {number} focus_lon
     * @returns {string}
     */
    stepAutocompleteJson(prefix, limit, focus_lat, focus_lon) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +limit;
            const val3 = +focus_lat;
            const val4 = +focus_lon;
            const ptr0 = passStringToWasm0(prefix, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepAutocompleteJson(this.__wbg_ptr, ptr0, len0, val2, val3, val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Advance a unified parallel Sans-I/O spatial enrichment step (`reverse` + `timezone` +
     * `spatial` + arbitrary static `TXGL` polygon `layers`).
     * @param {number} lat
     * @param {number} lon
     * @param {string} spec_json
     * @returns {string}
     */
    stepEnrichJson(lat, lon, spec_json) {
        let deferred4_0;
        let deferred4_1;
        try {
            const val2 = +lat;
            const val3 = +lon;
            const ptr0 = passStringToWasm0(spec_json, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepEnrichJson(this.__wbg_ptr, val2, val3, ptr0, len0);
            deferred4_0 = ret[0];
            deferred4_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred4_0, deferred4_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O serverless point-in-polygon lookup against any static `TXGL` archive.
     * @param {string} layer_path
     * @param {number} lat
     * @param {number} lon
     * @param {boolean} include_geometry
     * @param {number} max_matches
     * @returns {string}
     */
    stepLayerLookupJson(layer_path, lat, lon, include_geometry, max_matches) {
        let deferred6_0;
        let deferred6_1;
        try {
            const val2 = +lat;
            const val3 = +lon;
            const val4 = +include_geometry;
            const val5 = +max_matches;
            const ptr0 = passStringToWasm0(layer_path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepLayerLookupJson(this.__wbg_ptr, ptr0, len0, val2, val3, val4, val5);
            deferred6_0 = ret[0];
            deferred6_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred6_0, deferred6_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O serverless nearby or relational spatial search step across planet
     * shards and mounted private overlays (`TXGO` + in-memory mounts).
     * @param {string} req_json
     * @returns {string}
     */
    stepNearbyJson(req_json) {
        let deferred2_0;
        let deferred2_1;
        try {
            const ptr0 = passStringToWasm0(req_json, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepNearbyJson(this.__wbg_ptr, ptr0, len0);
            deferred2_0 = ret[0];
            deferred2_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred2_0, deferred2_1, 1);
        }
    }
    /**
     * Pre-warm `router.txg` root (and optionally the enclosing regional shard root + macro admin
     * polygons when finite `lat`/`lon` are passed; pass `NaN` to prefetch the planet router only).
     * @param {number} lat
     * @param {number} lon
     * @returns {string}
     */
    stepPrefetchJson(lat, lon) {
        let deferred1_0;
        let deferred1_1;
        try {
            const ret = wasm.txgclient_stepPrefetchJson(this.__wbg_ptr, lat, lon);
            deferred1_0 = ret[0];
            deferred1_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O reverse geocoding step.
     * @param {number} lat
     * @param {number} lon
     * @param {number} limit
     * @returns {string}
     */
    stepReverseJson(lat, lon, limit) {
        let deferred1_0;
        let deferred1_1;
        try {
            const ret = wasm.txgclient_stepReverseJson(this.__wbg_ptr, lat, lon, limit);
            deferred1_0 = ret[0];
            deferred1_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O forward search step (automatically reuses a stateful `SearchSession`
     * across `NeedRanges` wakeups to eliminate `O(R²)` stage re-execution!).
     * Pass `NaN` for `focus_lat`/`focus_lon` when unfocused.
     * @param {string} query
     * @param {number} limit
     * @param {number} focus_lat
     * @param {number} focus_lon
     * @returns {string}
     */
    stepSearchJson(query, limit, focus_lat, focus_lon) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +limit;
            const val3 = +focus_lat;
            const val4 = +focus_lon;
            const ptr0 = passStringToWasm0(query, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepSearchJson(this.__wbg_ptr, ptr0, len0, val2, val3, val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O structured geocoding step (JSON-serialized `TxgStructuredQuery`).
     * @param {string} query_json
     * @param {number} limit
     * @param {number} focus_lat
     * @param {number} focus_lon
     * @returns {string}
     */
    stepStructuredJson(query_json, limit, focus_lat, focus_lon) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +limit;
            const val3 = +focus_lat;
            const val4 = +focus_lon;
            const ptr0 = passStringToWasm0(query_json, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepStructuredJson(this.__wbg_ptr, ptr0, len0, val2, val3, val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O serverless IANA timezone lookup against a static `tz.txg` archive.
     * Pass `unix_ts` as Unix epoch seconds (e.g. `Math.floor(Date.now() / 1000)`).
     * @param {string} tz_path
     * @param {number} lat
     * @param {number} lon
     * @param {number} unix_ts
     * @returns {string}
     */
    stepTimezoneJson(tz_path, lat, lon, unix_ts) {
        let deferred5_0;
        let deferred5_1;
        try {
            const val2 = +lat;
            const val3 = +lon;
            const val4 = +unix_ts;
            const ptr0 = passStringToWasm0(tz_path, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepTimezoneJson(this.__wbg_ptr, ptr0, len0, val2, val3, val4);
            deferred5_0 = ret[0];
            deferred5_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred5_0, deferred5_1, 1);
        }
    }
    /**
     * Advance a Sans-I/O address verification step.
     * @param {string} query
     * @param {number} focus_lat
     * @param {number} focus_lon
     * @returns {string}
     */
    stepVerifyJson(query, focus_lat, focus_lon) {
        let deferred4_0;
        let deferred4_1;
        try {
            const val2 = +focus_lat;
            const val3 = +focus_lon;
            const ptr0 = passStringToWasm0(query, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
            const len0 = WASM_VECTOR_LEN;
            const ret = wasm.txgclient_stepVerifyJson(this.__wbg_ptr, ptr0, len0, val2, val3);
            deferred4_0 = ret[0];
            deferred4_1 = ret[1];
            return getStringFromWasm0(ret[0], ret[1]);
        } finally {
            wasm.__wbindgen_free(deferred4_0, deferred4_1, 1);
        }
    }
    /**
     * Unmount an in-memory overlay (or remove a static `TXGO` overlay path) by name.
     * @param {string} name
     * @returns {boolean}
     */
    unmountOverlay(name) {
        const ptr0 = passStringToWasm0(name, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.txgclient_unmountOverlay(this.__wbg_ptr, ptr0, len0);
        return ret !== 0;
    }
}
if (Symbol.dispose) TxgClient.prototype[Symbol.dispose] = TxgClient.prototype.free;

/**
 * Encode any WGS84 `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles, Quadkey,
 * DMS, WKT, and `geo:` URI with zero network or index I/O.
 * @param {number} lat
 * @param {number} lon
 * @returns {string}
 */
export function encodeSpatialJson(lat, lon) {
    let deferred1_0;
    let deferred1_1;
    try {
        const ret = wasm.encodeSpatialJson(lat, lon);
        deferred1_0 = ret[0];
        deferred1_1 = ret[1];
        return getStringFromWasm0(ret[0], ret[1]);
    } finally {
        wasm.__wbindgen_free(deferred1_0, deferred1_1, 1);
    }
}

/**
 * Parse any supported direct spatial/GIS input (`s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, Plus Code,
 * DMS/DDM, WKT, `geo:` URI, map URL, or decimal coords) with zero network or index I/O.
 * @param {string} query
 * @returns {string}
 */
export function parseDirectLocationJson(query) {
    let deferred2_0;
    let deferred2_1;
    try {
        const ptr0 = passStringToWasm0(query, wasm.__wbindgen_malloc, wasm.__wbindgen_realloc);
        const len0 = WASM_VECTOR_LEN;
        const ret = wasm.parseDirectLocationJson(ptr0, len0);
        deferred2_0 = ret[0];
        deferred2_1 = ret[1];
        return getStringFromWasm0(ret[0], ret[1]);
    } finally {
        wasm.__wbindgen_free(deferred2_0, deferred2_1, 1);
    }
}
function __wbg_get_imports() {
    const import0 = {
        __proto__: null,
        __wbg___wbindgen_throw_4c88d8bf264fd984: function(arg0, arg1) {
            throw new Error(getStringFromWasm0(arg0, arg1));
        },
        __wbindgen_generic_0000000000000001: function(arg0, arg1) {
            // Cast intrinsic for `Ref(String) -> Externref`.
            const ret = getStringFromWasm0(arg0, arg1);
            return ret;
        },
        __wbindgen_init_externref_table: function() {
            const table = wasm.__wbindgen_externrefs;
            table.set(0, undefined);
            table.set(1024, undefined);
            table.set(1025, null);
            table.set(1026, true);
            table.set(1027, false);
        },
    };
    return {
        __proto__: null,
        "./texspace_wasm_bg.js": import0,
    };
}

const TexspaceWasmFinalization = (typeof FinalizationRegistry === 'undefined')
    ? { register: () => {}, unregister: () => {} }
    : new FinalizationRegistry(ptr => wasm.__wbg_texspacewasm_free(ptr, 1));
const TxgClientFinalization = (typeof FinalizationRegistry === 'undefined')
    ? { register: () => {}, unregister: () => {} }
    : new FinalizationRegistry(ptr => wasm.__wbg_txgclient_free(ptr, 1));

function getStringFromWasm0(ptr, len) {
    ptr = ptr >>> 0;
    return decodeText(getUint8ArrayMemory0().subarray(ptr, ptr + len));
}

let cachedUint8ArrayMemory0 = null;
function getUint8ArrayMemory0() {
    if (cachedUint8ArrayMemory0 === null || cachedUint8ArrayMemory0.byteLength === 0) {
        cachedUint8ArrayMemory0 = new Uint8Array(wasm.memory.buffer);
    }
    return cachedUint8ArrayMemory0;
}

function isLikeNone(x) {
    return x === undefined || x === null;
}

function passArray8ToWasm0(arg, malloc) {
    const ptr = malloc(arg.length * 1, 1) >>> 0;
    getUint8ArrayMemory0().set(arg, ptr / 1);
    WASM_VECTOR_LEN = arg.length;
    return ptr;
}

function passStringToWasm0(arg, malloc, realloc) {
    if (realloc === undefined) {
        const buf = cachedTextEncoder.encode(arg);
        const ptr = malloc(buf.length, 1) >>> 0;
        getUint8ArrayMemory0().subarray(ptr, ptr + buf.length).set(buf);
        WASM_VECTOR_LEN = buf.length;
        return ptr;
    }

    let len = arg.length;
    let ptr = malloc(len, 1) >>> 0;

    const mem = getUint8ArrayMemory0();

    let offset = 0;

    for (; offset < len; offset++) {
        const code = arg.charCodeAt(offset);
        if (code > 0x7F) break;
        mem[ptr + offset] = code;
    }
    if (offset !== len) {
        if (offset !== 0) {
            arg = arg.slice(offset);
        }
        ptr = realloc(ptr, len, len = offset + arg.length * 3, 1) >>> 0;
        const view = getUint8ArrayMemory0().subarray(ptr + offset, ptr + len);
        const ret = cachedTextEncoder.encodeInto(arg, view);

        offset += ret.written;
        ptr = realloc(ptr, len, offset, 1) >>> 0;
    }

    WASM_VECTOR_LEN = offset;
    return ptr;
}

function takeFromExternrefTable0(idx) {
    const value = wasm.__wbindgen_externrefs.get(idx);
    wasm.__externref_table_dealloc(idx);
    return value;
}

let cachedTextDecoder = new TextDecoder('utf-8', { ignoreBOM: true });
cachedTextDecoder.decode();
const MAX_SAFARI_DECODE_BYTES = 2146435072;
let numBytesDecoded = 0;
function decodeText(bytes) {
    numBytesDecoded += bytes.length;
    if (numBytesDecoded >= MAX_SAFARI_DECODE_BYTES) {
        cachedTextDecoder = new TextDecoder('utf-8', { ignoreBOM: true });
        cachedTextDecoder.decode();
        numBytesDecoded = bytes.length;
    }
    return cachedTextDecoder.decode(bytes);
}

const cachedTextEncoder = new TextEncoder();

if (!('encodeInto' in cachedTextEncoder)) {
    cachedTextEncoder.encodeInto = function (arg, view) {
        const buf = cachedTextEncoder.encode(arg);
        view.set(buf);
        return {
            read: arg.length,
            written: buf.length
        };
    };
}

let WASM_VECTOR_LEN = 0;

let wasmModule, wasmInstance, wasm;
function __wbg_finalize_init(instance, module) {
    wasmInstance = instance;
    wasm = instance.exports;
    wasmModule = module;
    cachedUint8ArrayMemory0 = null;
    wasm.__wbindgen_start();
    return wasm;
}

async function __wbg_load(module, imports) {
    if (typeof Response === 'function' && module instanceof Response) {
        if (!module.ok) {
            throw new Error(`failed to fetch Wasm: ${module.status} ${module.statusText} fetching '${module.url}'`);
        }

        if (typeof WebAssembly.instantiateStreaming === 'function') {
            try {
                return await WebAssembly.instantiateStreaming(module, imports);
            } catch (e) {
                const validResponse = expectedResponseType(module.type);

                if (validResponse && module.headers.get('Content-Type') !== 'application/wasm') {
                    console.warn("`WebAssembly.instantiateStreaming` failed because your server does not serve Wasm with `application/wasm` MIME type. Falling back to `WebAssembly.instantiate` which is slower. Original error:\n", e);

                } else { throw e; }
            }
        }

        const bytes = await module.arrayBuffer();
        return await WebAssembly.instantiate(bytes, imports);
    } else {
        const instance = await WebAssembly.instantiate(module, imports);

        if (instance instanceof WebAssembly.Instance) {
            return { instance, module };
        } else {
            return instance;
        }
    }

    function expectedResponseType(type) {
        switch (type) {
            case 'basic': case 'cors': case 'default': return true;
        }
        return false;
    }
}

function initSync(module) {
    if (wasm !== undefined) return wasm;


    if (module !== undefined) {
        if (Object.getPrototypeOf(module) === Object.prototype) {
            ({module} = module)
        } else {
            console.warn('using deprecated parameters for `initSync()`; pass a single object instead')
        }
    }

    const imports = __wbg_get_imports();
    if (!(module instanceof WebAssembly.Module)) {
        module = new WebAssembly.Module(module);
    }
    const instance = new WebAssembly.Instance(module, imports);
    return __wbg_finalize_init(instance, module);
}

let __wbg_init_promise;
async function __wbg_init(module_or_path) {
    if (wasm !== undefined) return wasm;
    if (__wbg_init_promise === undefined) {
        __wbg_init_promise = __wbg_init_once(module_or_path);
        __wbg_init_promise.catch(() => { __wbg_init_promise = undefined; });
    }
    return __wbg_init_promise;
}

async function __wbg_init_once(module_or_path) {

    if (module_or_path !== undefined) {
        if (Object.getPrototypeOf(module_or_path) === Object.prototype) {
            ({module_or_path} = module_or_path)
        } else {
            console.warn('using deprecated parameters for the initialization function; pass a single object instead')
        }
    }

    if (module_or_path === undefined) {
        module_or_path = new URL('texspace_wasm_bg.wasm', import.meta.url);
    }
    const imports = __wbg_get_imports();

    if (typeof module_or_path === 'string' || (typeof Request === 'function' && module_or_path instanceof Request) || (typeof URL === 'function' && module_or_path instanceof URL)) {
        module_or_path = fetch(module_or_path);
    }

    const { instance, module } = await __wbg_load(await module_or_path, imports);

    return __wbg_finalize_init(instance, module);
}

export { initSync, __wbg_init as default };
