# texspace Developer Documentation

**Serverless planet-scale geocoding.** Query **450M+ global rooftops**, **IANA timezones**, **arbitrary polygon spatial joins (`TXGL`)**, **private overlays (`TXGO` / `mountGeoJSON`)**, and **relational nearby search** directly from static files over HTTP `206 Partial Content` Range requests — in browsers, Cloudflare Workers, Node/Deno/Bun, offline iOS/Android, or self-hosted Rust/Python/DuckDB — with **zero backend servers and zero per-request API fees**.

> **Interactive Docs Portal:** Browse these guides with live in-browser WASM "Run Live" examples at [texspace.dev/docs](https://texspace.dev/docs).

---

## Choose Your Path

| If you want to… | Start here |
|---|---|
| Geocode in 5 minutes from JS/TS, React, MapLibre, or CLI (0 servers) | [Quickstart](quickstart.md) |
| Drop a zero-API-fee address autocomplete into a checkout `<form>` | [Checkout UI, React & MapLibre Guide](guides/checkout-and-ui.md) |
| Run serverless Point-in-Polygon joins & `enrich()` (Census, FEMA, zones) | [Serverless Spatial Joins (`TXGL` & `enrich`)](guides/serverless-spatial-joins.md) |
| Search your own private stores/warehouses & run `"within Xkm of"` queries | [Private Overlays (`TXGO`) & Nearby Search](guides/private-overlays-and-nearby.md) |
| Host static `.txg` archives on R2/S3, deploy a Worker, or run `texspace serve` | [Deployment & Self-Hosting Guide](guides/deployment-and-self-hosting.md) |
| Look up exact JS/TS SDK methods, types, and response schemas | [JavaScript & TypeScript SDK Reference](reference/js-sdk.md) |
| Look up every CLI subcommand, REST endpoint, and MCP tool | [CLI, HTTP API & MCP Reference](reference/cli-and-http-api.md) |
| Embed offline in Rust, Python, DuckDB SQL, C ABI, iOS Swift, or Android Kotlin | [Embedded SDKs (Rust, Python, DuckDB, Mobile)](reference/embedded-sdks.md) |
| Understand how spatial-first S2 intersection, fuzzy rescue & conflation work | [Architecture & Ranking Deep Dive](architecture.md) |
| Read the byte-level binary specification for `TXGR`, `TXGS`, `TXGZ`, `TXGL`, `TXGO` | [TXG Binary Specification](../TXG_SPEC.md) |

---

## Documentation Map (Diátaxis Structure)

### Tutorials (Learn by Doing)
- [Quickstart](quickstart.md) — First serverless search, checkout form, MapLibre map, CLI query, and self-hosted server in 5 minutes.

### How-To Guides (Solve a Real Task)
- [Serverless Spatial Joins (`TXGL` & `enrich()`)](guides/serverless-spatial-joins.md) — Pack any GeoJSON polygon layer into a static `.txg` file and join it in parallel with reverse geocoding, IANA timezones, and spatial grid IDs.
- [Private Overlays (`TXGO`, `mountGeoJSON`) & Serverless Nearby Search](guides/private-overlays-and-nearby.md) — Fuse private stores, warehouses, or EV chargers into planet search, autocomplete, reverse, and natural-language `"within 2km of ..."` queries.
- [Checkout Autocomplete, React & MapLibre UI](guides/checkout-and-ui.md) — `<texspace-address-input>`, `<TexspaceAddressInput />`, `useTexspace()`, automatic GeoIP proximity, form autofill, deliverability verification, and `TexspaceControl`.
- [Deployment, Caching & Self-Hosting](guides/deployment-and-self-hosting.md) — Cloudflare R2 / AWS S3 CORS config, zero-egress Workers, `warm()` pre-warming, `texspace serve` + systemd + Caddy + Docker, `texspace update`, and live `--osm-sync minute`.

### Reference (Exact Contracts)
- [JavaScript & TypeScript SDK Reference](reference/js-sdk.md) — `texspace`, `texspace/element`, `texspace/react`, `texspace/maplibre`, transports, and full TypeScript schemas.
- [CLI, HTTP API & MCP Server Reference](reference/cli-and-http-api.md) — All CLI commands, Pelias-compatible + compact REST endpoints, OpenAPI 3.1, `/llms.txt`, and 9 stdio MCP tools.
- [Embedded SDKs Reference](reference/embedded-sdks.md) — Rust (`texspace-txg`, `texspace-engine`), Python (`ctypes`), DuckDB C-API SQL extension, C ABI (`texspace.h`), and iOS/Android offline packs.
- [TXG Binary Format Specification](../TXG_SPEC.md) — Wire layout for `TXGR`, `TXGS`, `TXGZ`, `TXGL`, and `TXGO`.

### Explanation (How & Why It Works)
- [Architecture & Spatial-First Geocoding](architecture.md) — S2 CellUnion intersection, Hilbert clustering, 4-tier address conflation, bounded Damerau-Levenshtein fuzzy tolerance, non-Latin romanization, GBDT + Platt calibration, and direct spatial formats.
- [Benchmarks & Evaluation Reports](../eval/third_party_global_holdout_report.md) — Blind 440-query 5-continent third-party civic holdout and MESSY STREETS web-address evaluations.

---

## Live Public Endpoints & Assets

| Resource | URL | Notes |
|---|---|---|
| Planet TXG v2 Archive (128 shards, 8.80 GB) | `https://shards.texspace.dev/txg/v2` | Static HTTP `206 Partial Content`, CORS `*`, immutable edge-cached |
| IANA Timezone Archive (`4.6 MB`) | `https://shards.texspace.dev/txg/v2/tz.txg` | All 444 IANA zones + embedded TZif v2/v3 DST rules |
| US States Polygon Layer (`283 KB`) | `https://shards.texspace.dev/txg/v2/layers/us_states.txg` | Live `TXGL` spatial-join demo layer (52 features, 6,290 polygons) |
| World Countries Polygon Layer (`2.7 MB`) | `https://shards.texspace.dev/txg/v2/layers/world_countries.txg` | Live `TXGL` spatial-join demo layer (172 features, 67,813 polygons) |
| Hosted API & GeoIP | `https://api.texspace.dev` | `/v1/search`, `/v1/verify`, `/v1/geoip`, `/openapi.json`, `/llms.txt` |
| Interactive Checkout Demo | `https://texspace.dev/checkout` | `<texspace-address-input>` with GeoIP focus & form autofill |
| Private Zero-Upload Batch CSV | `https://texspace.dev/batch` | Client-side browser WASM CSV geocoder |
| Serverless MapLibre + PMTiles Demo | `https://nside.github.io/texspace/` | Hosted on GitHub Pages, 0 servers |
