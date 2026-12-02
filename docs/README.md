---
title: Developer Documentation
description: Build checkout autocomplete, store locators, interactive maps, territory enrichment, private batch CSV geocoding, AI agent tools, and offline mobile search — without geocoding APIs or servers.
eyebrow: texspace Documentation · MIT License
section: home
order: 0
---

# Build location features without geocoding APIs or servers.

Ship checkout address autofill, store locators, interactive maps, territory point-in-polygon enrichment, private batch CSV geocoding, AI agent tools, and offline mobile search — backed by **450M+ global rooftops** with zero API keys, zero customer PII uploaded, and permanent data-storage rights under the MIT license.

## What Are You Building?

<!-- use-case-grid -->

| Product Use Case | Replaces | Start Here |
|---|---|---|
| **Checkout & Address Verification** | Google Places Autocomplete, Smarty, Loqate | [Checkout & Verification](use-cases/checkout-autocomplete.md) |
| **Store Locators & Nearby Search** | Algolia GeoSearch, Mapbox Search, custom PostGIS | [Store Locators & Nearby](use-cases/store-locators.md) |
| **Interactive Maps & Location Search** | Mapbox Search JS, Google Maps Places | [Interactive Maps](use-cases/interactive-maps.md) |
| **Territory & Data Enrichment** | Managed PostGIS PIP APIs, Carto | [Territory & Data Enrichment](use-cases/territory-enrichment.md) |
| **Private Batch CSV & Warehouse SQL** | Paid bulk CSV tools, ToS-restricted batch APIs | [Batch CSV & Warehouse SQL](use-cases/batch-and-analytics.md) |
| **AI Agents & MCP Tools** | External geocoding tools, hallucinated coordinates | [AI Agents & MCP](use-cases/ai-agents-mcp.md) |
| **Offline Mobile & Air-Gapped Apps** | Online-only mobile location SDKs | [Offline Mobile Apps](use-cases/offline-mobile.md) |

## Getting Started & Guides

- [5-Minute Quickstart](quickstart.md) — Run your first search, verify, enrich, or local server in minutes.
- [Address Search, Typos & Verification](guides/address-search-and-typos.md) — Automatic spelling correction, unit extraction, and deliverability statuses.
- [Coordinates & Spatial Grids](guides/coordinates-and-grids.md) — Zero-network conversion across decimal coords, DMS, Plus Codes, H3, S2, map tiles, and WKT.
- [Hosting, Caching & Self-Hosting](guides/deployment-and-self-hosting.md) — Public CDN vs. your own S3/R2 bucket, Cloudflare Workers, Docker, systemd, and live OpenStreetMap updates.

## Technical Reference & Internals

- [JavaScript & TypeScript SDK Reference](reference/js-sdk.md) — Complete methods, options, transports, and TypeScript schemas.
- [CLI Reference](reference/cli.md) — Every command for querying, packing custom boundaries/overlays, downloading shards, and running servers.
- [HTTP REST API Reference](reference/http-api.md) — Pelias-compatible GeoJSON and `?format=compact` endpoints, OpenAPI 3.1, and `/llms.txt`.
- [Embedded SDKs Reference](reference/embedded-sdks.md) — Rust, Python, DuckDB SQL extension, C ABI, and iOS/Android mobile packs.
- [Architecture](architecture.md) & [TXG Binary Specification](../TXG_SPEC.md) — How spatial-first intersection, Hilbert clustering, and static byte-range archives work under the hood.
