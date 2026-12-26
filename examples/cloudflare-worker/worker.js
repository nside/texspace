/**
 * Zero-server global geocoding Cloudflare Worker powered by texspace-txg (HTTP Range + WASM).
 *
 * Queries all 529.8M global rooftops directly from static `.txg` v4 files in Cloudflare R2
 * via HTTP `206 Partial Content` Range requests — $0 idle compute, no Postgres/Elasticsearch.
 *
 * Endpoints:
 *   GET /v1/search?text=10+Downing+Street,+London
 *   GET /v1/verify?text=4865+Mission+St+Apt+4B+94112+Sacramento
 *   GET /v1/autocomplete?text=4865+Miss&focus.point.lat=37.72&focus.point.lon=-122.44
 *   GET /v1/reverse?point.lat=37.7485&point.lon=-122.5020
 */

import wasmModule from "../../js/wasm/texspace_wasm_bg.wasm";
import { handleRequest } from "./handler.mjs";

export default {
  fetch(request, env) {
    return handleRequest(request, env, wasmModule);
  },
};
