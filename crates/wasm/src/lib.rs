//! Pure-Rust WebAssembly geocoding, autocomplete, reverse, and address verification bindings.
//!
//! Exposes two browser/edge engines:
//! - [`TxgClient`] — Sans-I/O HTTP-Range client for serverless planet-scale `.txg` v2 archives.
//! - [`TexspaceWasm`] — Offline single-city `.txw` / `.txw.zst` bundle engine.

#[cfg(feature = "offline-txw")]
mod txw;

#[cfg(feature = "offline-txw")]
pub use txw::{encode_txw, PackHeader, WasmAddress, WasmEntity, WasmIndex, TXW_MAGIC};

use serde::Serialize;
use serde_json::json;
use wasm_bindgen::prelude::*;

/// JavaScript / TypeScript WebAssembly handle for offline browser geocoding.
#[cfg(feature = "offline-txw")]
#[wasm_bindgen]
pub struct TexspaceWasm {
    inner: WasmIndex,
}

#[cfg(feature = "offline-txw")]
#[wasm_bindgen]
impl TexspaceWasm {
    /// Load a compressed `.txw.zst` browser pack directly in memory (pure-Rust `ruzstd`).
    #[wasm_bindgen(js_name = fromZstdBytes)]
    pub fn from_zstd_bytes(bytes: &[u8]) -> Result<TexspaceWasm, JsValue> {
        let inner = WasmIndex::from_zstd_bytes(bytes).map_err(|e| JsValue::from_str(&e))?;
        Ok(Self { inner })
    }

    /// Load an uncompressed `.txw` browser pack.
    #[wasm_bindgen(js_name = fromBytes)]
    pub fn from_bytes(bytes: &[u8]) -> Result<TexspaceWasm, JsValue> {
        let inner = WasmIndex::from_bytes(bytes).map_err(|e| JsValue::from_str(&e))?;
        Ok(Self { inner })
    }

    /// Return pack metadata & entity/rooftop counts as JSON.
    #[wasm_bindgen(js_name = statsJson)]
    pub fn stats_json(&self) -> String {
        self.inner.stats().to_string()
    }

    /// Forward geocode an address, street, POI, or coordinate offline; returns JSON string.
    #[wasm_bindgen(js_name = searchJson)]
    pub fn search_json(
        &self,
        query: &str,
        limit: usize,
        focus_lat: Option<f64>,
        focus_lon: Option<f64>,
    ) -> String {
        self.inner
            .search(query, limit, focus_lat.zip(focus_lon))
            .to_string()
    }

    /// Incremental typeahead autocomplete with UTF-8 `highlights` spans and `components`.
    #[wasm_bindgen(js_name = autocompleteJson)]
    pub fn autocomplete_json(
        &self,
        prefix: &str,
        limit: usize,
        focus_lat: Option<f64>,
        focus_lon: Option<f64>,
    ) -> String {
        self.inner
            .autocomplete(prefix, limit, focus_lat.zip(focus_lon))
            .to_string()
    }

    /// Offline reverse geocoding (`(lat, lon)` -> nearest rooftop/street/POI).
    #[wasm_bindgen(js_name = reverseJson)]
    pub fn reverse_json(&self, lat: f64, lon: f64, limit: usize) -> String {
        self.inner.reverse(lat, lon, limit).to_string()
    }

    /// Offline address verification & standardization.
    #[wasm_bindgen(js_name = verifyJson)]
    pub fn verify_json(&self, query: &str) -> String {
        self.inner.verify(query).to_string()
    }
}

type ActiveSearch = (String, usize, Option<u64>, Option<u64>, texspace_txg::SearchSession);

/// Sans-I/O HTTP-Range client for cloud-native `.txg` v2/v3 archives (`router.txg` + 128 `shards/*.txg`).
///
/// Works in Browsers, Cloudflare Workers, Deno, Bun, and Node.js with zero backend servers:
/// call `beginQuery()`, loop `step*Json()` -> `Promise.all(fetch Range)` -> `provideRange(...)`
/// -> `finishRound()` until `{"done": true, "result": ...}`.
#[wasm_bindgen]
pub struct TxgClient {
    target: texspace_txg::TxgTarget,
    cache: texspace_txg::TxgCache,
    active_search: Option<ActiveSearch>,
}

#[wasm_bindgen]
impl TxgClient {
    /// Create a global multi-shard TXG client anchored at `router.txg`.
    #[wasm_bindgen(js_name = routed)]
    pub fn routed(router_path: &str) -> Self {
        Self {
            target: texspace_txg::TxgTarget::Routed {
                router_path: router_path.to_string(),
            },
            cache: texspace_txg::TxgCache::new(),
            active_search: None,
        }
    }

    /// Create a standalone single-shard TXG client (e.g. `us_ca.txg`).
    #[wasm_bindgen(js_name = singleShard)]
    pub fn single_shard(shard_path: &str) -> Self {
        Self {
            target: texspace_txg::TxgTarget::SingleShard {
                shard_path: shard_path.to_string(),
            },
            cache: texspace_txg::TxgCache::new(),
            active_search: None,
        }
    }

    /// Reset per-query telemetry counters before starting a new query loop.
    #[wasm_bindgen(js_name = beginQuery)]
    pub fn begin_query(&mut self) {
        self.active_search = None;
        self.cache.begin_query();
    }

    /// Supply fetched bytes for one `RangeReq` emitted by `step*Json()`.
    #[wasm_bindgen(js_name = provideRange)]
    pub fn provide_range(
        &mut self,
        path: &str,
        offset: f64,
        len: u32,
        clamp_eof: bool,
        bytes: &[u8],
    ) {
        self.cache.insert_single_range(
            texspace_txg::RangeReq {
                path: path.to_string(),
                offset: offset.max(0.0) as u64,
                len,
                clamp_eof,
            },
            bytes.to_vec(),
        );
    }

    /// Mark one parallel `Promise.all` fetch round complete (increments `rtt_rounds`).
    #[wasm_bindgen(js_name = finishRound)]
    pub fn finish_round(&mut self) {
        self.cache.finish_round();
    }

    /// Advance a Sans-I/O forward search step (automatically reuses a stateful `SearchSession`
    /// across `NeedRanges` wakeups to eliminate `O(R²)` stage re-execution!).
    /// Pass `NaN` for `focus_lat`/`focus_lon` when unfocused.
    #[wasm_bindgen(js_name = stepSearchJson)]
    pub fn step_search_json(
        &mut self,
        query: &str,
        limit: usize,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let fla = focus_lat.is_finite().then_some(focus_lat);
        let flo = focus_lon.is_finite().then_some(focus_lon);
        let key_la = fla.map(f64::to_bits);
        let key_lo = flo.map(f64::to_bits);
        let reuse = self.active_search.as_ref().is_some_and(|(q, l, la, lo, _)| {
            q == query && *l == limit && *la == key_la && *lo == key_lo
        });
        if !reuse {
            let opts = texspace_txg::TxgQueryOptions {
                limit,
                focus_lat: fla,
                focus_lon: flo,
            };
            self.active_search = Some((
                query.to_string(),
                limit,
                key_la,
                key_lo,
                texspace_txg::SearchSession::new(self.target.clone(), query, opts),
            ));
        }
        let step_res = self
            .active_search
            .as_mut()
            .expect("active_search just initialized")
            .4
            .step(&mut self.cache);
        if !matches!(step_res, Ok(texspace_txg::Step::NeedRanges(_))) {
            self.active_search = None;
        }
        serialize_txg_step(step_res)
    }

    /// Advance a Sans-I/O address verification step.
    #[wasm_bindgen(js_name = stepVerifyJson)]
    pub fn step_verify_json(
        &mut self,
        query: &str,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let opts = texspace_txg::TxgQueryOptions {
            limit: 5,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_verify(
            &self.target,
            &mut self.cache,
            query,
            &opts,
        ))
    }

    /// Advance a Sans-I/O checkout autocomplete step.
    #[wasm_bindgen(js_name = stepAutocompleteJson)]
    pub fn step_autocomplete_json(
        &mut self,
        prefix: &str,
        limit: usize,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_autocomplete(
            &self.target,
            &mut self.cache,
            prefix,
            &opts,
        ))
    }

    /// Advance a Sans-I/O reverse geocoding step.
    #[wasm_bindgen(js_name = stepReverseJson)]
    pub fn step_reverse_json(&mut self, lat: f64, lon: f64, limit: usize) -> String {
        serialize_txg_step(texspace_txg::step_reverse(
            &self.target,
            &mut self.cache,
            lat,
            lon,
            limit,
        ))
    }

    /// Advance a Sans-I/O structured geocoding step (JSON-serialized `TxgStructuredQuery`).
    #[wasm_bindgen(js_name = stepStructuredJson)]
    pub fn step_structured_json(
        &mut self,
        query_json: &str,
        limit: usize,
        focus_lat: f64,
        focus_lon: f64,
    ) -> String {
        let sq: texspace_txg::TxgStructuredQuery = match serde_json::from_str(query_json) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "done": true, "error": format!("invalid structured query JSON: {e}") })
                    .to_string();
            }
        };
        let opts = texspace_txg::TxgQueryOptions {
            limit,
            focus_lat: focus_lat.is_finite().then_some(focus_lat),
            focus_lon: focus_lon.is_finite().then_some(focus_lon),
        };
        serialize_txg_step(texspace_txg::step_structured(
            &self.target,
            &mut self.cache,
            &sq,
            &opts,
        ))
    }

    /// Advance a Sans-I/O serverless IANA timezone lookup against a static `tz.txg` archive.
    /// Pass `unix_ts` as Unix epoch seconds (e.g. `Math.floor(Date.now() / 1000)`).
    #[wasm_bindgen(js_name = stepTimezoneJson)]
    pub fn step_timezone_json(
        &mut self,
        tz_path: &str,
        lat: f64,
        lon: f64,
        unix_ts: f64,
    ) -> String {
        let ts = if unix_ts.is_finite() {
            unix_ts as i64
        } else {
            0
        };
        serialize_txg_step(texspace_txg::step_timezone(
            tz_path,
            &mut self.cache,
            lat,
            lon,
            ts,
        ))
    }

    /// Pre-warm `router.txg` root (and optionally the enclosing regional shard root + macro admin
    /// polygons when finite `lat`/`lon` are passed; pass `NaN` to prefetch the planet router only).
    #[wasm_bindgen(js_name = stepPrefetchJson)]
    pub fn step_prefetch_json(&mut self, lat: f64, lon: f64) -> String {
        serialize_txg_step(texspace_txg::step_prefetch(
            &self.target,
            &mut self.cache,
            lat.is_finite().then_some(lat),
            lon.is_finite().then_some(lon),
        ))
    }

    /// Register a static HTTP-Range `TXGO` private overlay archive path or absolute URL.
    #[wasm_bindgen(js_name = addOverlayPath)]
    pub fn add_overlay_path(&mut self, path: &str) {
        self.cache.add_overlay_path(path);
    }

    /// Clear all registered static `TXGO` overlay paths.
    #[wasm_bindgen(js_name = clearOverlayPaths)]
    pub fn clear_overlay_paths(&mut self) {
        self.cache.clear_overlay_paths();
    }

    /// Mount an ephemeral in-memory array of private site objects (JSON array of `OverlaySiteInput`).
    #[wasm_bindgen(js_name = mountOverlayJson)]
    pub fn mount_overlay_json(&mut self, name: &str, sites_json: &str) -> Result<usize, JsValue> {
        let sites: Vec<texspace_txg::OverlaySiteInput> = serde_json::from_str(sites_json)
            .map_err(|e| JsValue::from_str(&format!("invalid overlay sites JSON: {e}")))?;
        Ok(self.cache.mount_overlay(name, sites))
    }

    /// Mount a GeoJSON `FeatureCollection` or `.geojsonl` string directly in RAM (0 CLI, 0 RTTs).
    #[wasm_bindgen(js_name = mountGeoJson)]
    pub fn mount_geojson(&mut self, name: &str, geojson_str: &str) -> Result<usize, JsValue> {
        self.cache
            .mount_geojson(name, geojson_str)
            .map_err(|e| JsValue::from_str(&e.to_string()))
    }

    /// Unmount an in-memory overlay (or remove a static `TXGO` overlay path) by name.
    #[wasm_bindgen(js_name = unmountOverlay)]
    pub fn unmount_overlay(&mut self, name: &str) -> bool {
        self.cache.unmount_overlay(name)
    }

    /// Advance a Sans-I/O serverless point-in-polygon lookup against any static `TXGL` archive.
    #[wasm_bindgen(js_name = stepLayerLookupJson)]
    pub fn step_layer_lookup_json(
        &mut self,
        layer_path: &str,
        lat: f64,
        lon: f64,
        include_geometry: bool,
        max_matches: usize,
    ) -> String {
        serialize_txg_step(texspace_txg::step_layer_lookup(
            layer_path,
            &mut self.cache,
            lat,
            lon,
            include_geometry,
            max_matches,
        ))
    }

    /// Advance a unified parallel Sans-I/O spatial enrichment step (`reverse` + `timezone` +
    /// `spatial` + arbitrary static `TXGL` polygon `layers`).
    #[wasm_bindgen(js_name = stepEnrichJson)]
    pub fn step_enrich_json(&mut self, lat: f64, lon: f64, spec_json: &str) -> String {
        let spec: texspace_txg::TxgEnrichSpec = match serde_json::from_str(spec_json) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "done": true, "error": format!("invalid enrich spec JSON: {e}") })
                    .to_string();
            }
        };
        serialize_txg_step(texspace_txg::step_enrich(
            &self.target,
            &mut self.cache,
            lat,
            lon,
            &spec,
        ))
    }

    /// Advance a Sans-I/O serverless nearby or relational spatial search step across planet
    /// shards and mounted private overlays (`TXGO` + in-memory mounts).
    #[wasm_bindgen(js_name = stepNearbyJson)]
    pub fn step_nearby_json(&mut self, req_json: &str) -> String {
        let req: texspace_txg::TxgNearbyRequest = match serde_json::from_str(req_json) {
            Ok(v) => v,
            Err(e) => {
                return json!({ "done": true, "error": format!("invalid nearby request JSON: {e}") })
                    .to_string();
            }
        };
        serialize_txg_step(texspace_txg::step_nearby(&self.target, &mut self.cache, &req))
    }

    /// Lifetime cache telemetry (`cached_blocks`, `total_bytes_fetched`, `total_range_requests`, `total_cache_hits`).
    #[wasm_bindgen(js_name = cacheStatsJson)]
    pub fn cache_stats_json(&self) -> String {
        json!({
            "cached_blocks": self.cache.cached_block_count(),
            "total_bytes_fetched": self.cache.total_bytes_fetched,
            "total_range_requests": self.cache.total_range_requests,
            "total_cache_hits": self.cache.total_cache_hits,
        })
        .to_string()
    }
}

/// Encode any WGS84 `(lat, lon)` into S2, H3, Geohash, Plus Code, Slippy tiles, Quadkey,
/// DMS, WKT, and `geo:` URI with zero network or index I/O.
#[wasm_bindgen(js_name = encodeSpatialJson)]
pub fn encode_spatial_json(lat: f64, lon: f64) -> String {
    match texspace_spatial::encode_spatial(lat, lon) {
        Some(enc) => serde_json::to_string(&enc).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    }
}

/// Parse any supported direct spatial/GIS input (`s2:`, `h3:`, `z/x/y`, `qk:`, `gh:`, Plus Code,
/// DMS/DDM, WKT, `geo:` URI, map URL, or decimal coords) with zero network or index I/O.
#[wasm_bindgen(js_name = parseDirectLocationJson)]
pub fn parse_direct_location_json(query: &str) -> String {
    match texspace_spatial::parse_direct_location(query) {
        Some(loc) => serde_json::to_string(&loc).unwrap_or_else(|_| "null".to_string()),
        None => "null".to_string(),
    }
}

fn serialize_txg_step<T: Serialize, E: std::fmt::Display>(
    res: Result<texspace_txg::Step<T>, E>,
) -> String {
    match res {
        Ok(texspace_txg::Step::NeedRanges(ranges)) => json!({
            "done": false,
            "ranges": ranges,
        })
        .to_string(),
        Ok(texspace_txg::Step::Done(result)) => json!({
            "done": true,
            "result": result,
        })
        .to_string(),
        Err(e) => json!({
            "done": true,
            "error": e.to_string(),
        })
        .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_pack_encode_decode_search_autocomplete_reverse_verify() {
        let header = PackHeader {
            id: "test_sf".into(),
            name: "San Francisco Test".into(),
            bbox: [37.70, -122.52, 37.82, -122.35],
            entities: 2,
            addresses: 2,
        };
        let entities = vec![
            WasmEntity {
                layer: 1,
                lat: 37.72047,
                lon: -122.43765,
                pop_u8: 180,
                name: "Mission Street".into(),
                context: "San Francisco, California".into(),
                norm: "mission st".into(),
            },
            WasmEntity {
                layer: 3,
                lat: 37.81993,
                lon: -122.47826,
                pop_u8: 250,
                name: "Golden Gate Bridge".into(),
                context: "San Francisco, California".into(),
                norm: "golden gate bridge".into(),
            },
        ];
        let addresses = vec![
            WasmAddress {
                street_idx: 0,
                lat: 37.72047,
                lon: -122.43765,
                hn: "4865".into(),
                hn_norm: "4865".into(),
                hn_num: Some(4865),
                postcode: "94112".into(),
            },
            WasmAddress {
                street_idx: 0,
                lat: 37.72087,
                lon: -122.43745,
                hn: "4869".into(),
                hn_norm: "4869".into(),
                hn_num: Some(4869),
                postcode: "94112".into(),
            },
        ];

        let raw = encode_txw(&header, &entities, &addresses);
        let idx = WasmIndex::from_bytes(&raw).unwrap();

        // Exact rooftop + unit extraction
        let s = idx.search("4865 Mission St Apt 4B, San Francisco 94112", 5, None);
        assert_eq!(s["results"][0]["match_level"], "rooftop");
        assert_eq!(s["results"][0]["deliverable"], true);
        assert_eq!(s["results"][0]["unit"], "Apt 4B");

        // Same-parity interpolation between 4865 and 4869 -> 4867
        let interp = idx.search("4867 Mission St", 3, None);
        assert_eq!(interp["results"][0]["match_level"], "interpolated");
        assert_eq!(interp["results"][0]["deliverable"], true);

        // Autocomplete with highlights
        let ac = idx.autocomplete("4865 Miss", 5, None);
        assert_eq!(ac["results"][0]["housenumber"], "4865");
        assert_eq!(ac["results"][0]["highlights"], json!([[0, 9]]));

        // Reverse geocoding
        let rev = idx.reverse(37.72048, -122.43764, 1);
        assert_eq!(rev["results"][0]["housenumber"], "4865");

        // Verify
        let ver = idx.verify("4865 Mission St 94112");
        assert_eq!(ver["verified"], true);
        assert_eq!(ver["status"], "verified_rooftop");
    }
}
