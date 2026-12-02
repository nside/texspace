# texspace Developer Documentation

**Build location features without geocoding APIs or servers.** Drop in address autocomplete, rooftop verification, store locators, territory point-in-polygon enrichment, private batch CSV geocoding, AI agent tools, or offline mobile search — all MIT-licensed with permanent storage rights and zero per-request fees.

> **Interactive Docs & Live Sandboxes:** Browse and run live in-browser examples at **[texspace.dev/docs](https://texspace.dev/docs)**.

---

## What Are You Building?

| Product Use Case | What You Ship | Start Here |
|---|---|---|
| **Checkout & Address Verification** | Drop-in `<texspace-address-input>` / React `<TexspaceAddressInput />` replacing Google Places ($0/mo, auto-fills `<form>`, zero PII uploaded) | [Use Cases: Checkout](use-cases.md#1-e-commerce-checkout--shipping-verification) · [UI Guide](guides/checkout-and-ui.md) |
| **Store Locators & Dispatch** | Fuse your own stores, warehouses, or EV chargers into global search & `"warehouses within 5km of <address>"` queries | [Use Cases: Store Locators](use-cases.md#2-store-locators-logistics--delivery-dispatch) · [Overlays & Nearby Guide](guides/private-overlays-and-nearby.md) |
| **Interactive Maps & Search** | Global MapLibre GL + PMTiles map + 450M-rooftop search bar hosted statically on GitHub Pages / Vercel ($0/mo) | [Use Cases: Maps](use-cases.md#3-interactive-maps--location-search) · [MapLibre Guide](guides/checkout-and-ui.md#3-maplibre-gl-drop-in-control-texspacemaplibre) |
| **Territory & Data Enrichment** | Serverless point-in-polygon joins (delivery zones, Census tracts, FEMA flood zones, sales regions) + reverse address + IANA timezone in parallel | [Use Cases: Enrichment](use-cases.md#4-territory-assignment-risk-scoring--point-in-polygon-enrichment) · [Spatial Joins Guide](guides/serverless-spatial-joins.md) |
| **Private Batch CSV & Analytics** | Geocode sensitive spreadsheets in the browser (0 rows uploaded) or vectorized at scale inside DuckDB SQL & Python | [Use Cases: Batch & SQL](use-cases.md#5-private-batch-geocoding--warehouse-analytics-browser-csv-duckdb-python) · [Embedded SDKs](reference/embedded-sdks.md) |
| **AI Agents & MCP Tools** | Give Claude, Cursor, or LLM pipelines 9 sub-2ms local geocoding, proximity, GeoIP, and timezone tools | [Use Cases: AI & MCP](use-cases.md#6-ai-agents--location-aware-workflows-mcp--compact-json) · [MCP Reference](reference/cli-and-http-api.md#3-model-context-protocol-mcp-server-texspace-mcp) |
| **Offline Mobile & Edge APIs** | Air-gapped iOS/Android metro packs (`5–35 MB`), zero-egress Cloudflare Workers, or self-hosted `texspace serve` | [Use Cases: Offline Mobile](use-cases.md#7-offline-mobile-field-apps--air-gapped-environments) · [Deployment Guide](guides/deployment-and-self-hosting.md) |

---

## Documentation Map

### Start Here
- [Product Use Cases & Solution Blueprints](use-cases.md) — End-to-end recipes for the 7 most common production use cases.
- [5-Minute Quickstart](quickstart.md) — Install and run your first query in JS/TS, HTML Checkout, React, MapLibre, CLI, or Self-Hosted API.

### How-To Guides
- [Checkout Autocomplete, React & MapLibre UI](guides/checkout-and-ui.md) — `<texspace-address-input>`, `<TexspaceAddressInput />`, `useTexspace()`, form autofill, GeoIP proximity, theming, and `TexspaceControl`.
- [Private Overlays & Serverless Nearby Search](guides/private-overlays-and-nearby.md) — Mount private GeoJSON in browser RAM (`mountGeoJSON`) or pack CSV/GeoJSON into static `TXGO` files (`pack-overlay`) and run relational `"within Xkm of"` queries.
- [Serverless Spatial Joins & Parallel `enrich()`](guides/serverless-spatial-joins.md) — Pack any GeoJSON polygons (`pack-layer`) into static `TXGL` files and join them with reverse geocoding, IANA timezones, and spatial grid IDs.
- [Deployment, Caching & Self-Hosting](guides/deployment-and-self-hosting.md) — Cloudflare R2 / S3 CORS setup, zero-egress Cloudflare Workers, `warm()` pre-warming, `texspace serve` + systemd + Docker, `texspace update`, and live `--osm-sync minute`.

### API & Technical Reference
- [JavaScript & TypeScript SDK Reference](reference/js-sdk.md) — Complete API contract, transports, and TypeScript schemas across `texspace`, `texspace/element`, `texspace/react`, and `texspace/maplibre`.
- [CLI, HTTP REST API & MCP Server Reference](reference/cli-and-http-api.md) — Every CLI subcommand, Pelias + `?format=compact` REST endpoint, OpenAPI 3.1, `/llms.txt`, and all 9 stdio MCP tools.
- [Embedded SDKs Reference](reference/embedded-sdks.md) — Rust (`texspace-txg`, `texspace-engine`), Python, DuckDB SQL extension (6 functions), C ABI (`texspace.h`), and iOS/Android mobile packs.

### Architecture & Specifications
- [Architecture & Spatial-First Geocoding](architecture.md) — How S2 footprint intersection, Hilbert clustering, 4-tier conflation, fuzzy typo rescue, romanization, and GBDT ranking work under the hood.
- [TXG Binary Format Specification](../TXG_SPEC.md) — Byte-level wire formats (`TXGR`, `TXGS`, `TXGZ`, `TXGL`, `TXGO`) and wire budgets.
- [Independent Benchmark Reports](../eval/third_party_global_holdout_report.md) — Blind 440-query 5-continent third-party holdout & MESSY STREETS evaluations.
