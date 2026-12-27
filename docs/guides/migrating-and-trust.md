---
title: Migrating, Comparisons & Security/Licensing FAQ
description: Side-by-side comparison against Google Maps, Mapbox, Pelias, and Nominatim, 3-minute migration recipes, MIT vs. ODbL permanent storage rules, HIPAA/GDPR privacy proof, and production SLA guidance.
eyebrow: Guide · Evaluation, Migration & Trust
section: guides
order: 5
demo_url: /checkout
demo_label: Compare Costs & Try Live Prototype
---

# Migrating, Comparisons & Security/Licensing FAQ

Choosing a geocoder isn't only a technical decision — engineering leads, security reviewers, and legal teams all need clear answers on **accuracy, total cost, permanent data storage rights, customer PII handling, self-hosted SLA ownership, and honest tradeoffs**. This guide puts every answer and migration recipe in one place.

## Side-by-Side Comparison

Accuracy numbers below come from our strictly independent **440-query, 9-country, 5-continent Third-Party Global Civic Holdout** and unified 12-suite benchmark (70 regression-gated metrics; [scorecard & scripts](../../eval/COMPETITOR_SCORECARD.md), zero records sampled from Overture, OSM, or OpenAddresses).

| Dimension | `texspace` (Static `.txg` v4) | `texspace` (Local `mmap`) | Google Maps / Places | HERE v7 | Mapbox v6 | Pelias / Geocode Earth | Nominatim |
|---|---|---|---|---|---|---|---|
| **Holdout Top-1 Accuracy** | **96.8%** (`14.0 m` p50) | **96.8%** (`14.0 m` p50) | 93.6% (`20.9 m`) | 90.9% (`14.6 m`) | 87.5% (`19.6 m`) | 76.6% (`23.4 m`) | — *(55.6% GH6 Messy)* |
| **Non-Address Holdout (319)** | **88.4%** (`0.0%` FPR) | **88.4%** (`0.0%` FPR) | 85.3% (`0.0%` FPR) | 66.8% (`27.5%`) | 33.2% (`22.5%`) | 60.2% (`47.5%`) | — |
| **Viewport Local Focus (84)** | **100.0%** Top-1 | **100.0%** Top-1 | 65.5% Top-1 | 86.9% Top-1 | 60.7% Top-1 | 39.3% Top-1 | — |
| **Reverse Geocoding (120 pts)** | **100.0%** (`2.6 m` med) | **100.0%** (`2.6 m` med) | 100.0% (`10.0 m`) | 100.0% (`4.6 m`) | 99.2% (`10.3 m`) | 99.2% (`2.6 m`) | — |
| **Focused Autocomplete (12ch)** | **98.2%** Top-5 | **98.2%** Top-5 | — | 96.5% Top-5 | 68.4% Top-5 | 93.0% Top-5 | — |
| **Nearby Search (Recall@15)** | **62.7%** (`100%` rad) | **62.7%** (`100%` rad) | — | 27.9% (`100%` rad) | 2.9% (`95.8%` rad) | 33.3% (`84.3%` rad) | — |
| **MESSY STREETS (1,000 web, GH6)** | **82.9%** *(97.4% GH4)* | **82.9%** *(97.4% GH4)* | 88.3% | 85.1% | 81.0% | 67.8% | 55.6% |
| **Cost per 1M Lookups** | **~$0.27** *(R2 storage)* | **$0** *(single $30/mo VPS)* | $5,000 *(Places: $2.83–$17/1k)* | $830 | $750–$5,000 | $500–$1,000 *(or 128 GB cluster)* | Free *(64–128 GB RAM box)* |
| **Server RAM Required** | **0 MB** *(runs in browser/edge)* | **128 MB–4 GB** *(mmap)* | Managed API | Managed API | Managed API | 64–128 GB | 64–128 GB |
| **Planet Storage** | **18 GB** *(`.txg` v4 on S3/R2)* | **18 GB** *(Deflate)* / **~22 GB** *(LZ4)* | Managed API | Managed API | Managed API | 300+ GB | 900 GB–1 TB |
| **Setup Time** | **0 sec** *(point to URL)* | **~5 min** *(sync `.txg` shards)* | API key + billing | API key + billing | API key + billing | 18–48 hrs indexing | 24–72 hrs indexing |
| **Permanent Coordinate Storage** | **Yes** *(MIT + OSMF Guideline)* | **Yes** *(MIT + OSMF Guideline)* | Restricted (§3.2.3(a)) | Restricted (enterprise) | Paid Permanent tier only | Yes | Yes |
| **Customer PII Sent to 3rd Party** | **None** *(anonymous Range reads)* | **None** *(inside your VPC)* | Every request logged | Every request logged | Every request logged | None *(self-hosted)* | None *(self-hosted)* |
| **Custom Polygons & Private Sites** | **Built-in** (`enrich`, `mountGeoJSON`) | **Built-in** (`pack-layer`, `pack-overlay`) | No *(separate stack)* | No *(separate stack)* | No *(separate stack)* | No | No |

See [texspace.dev/benchmarks](https://texspace.dev/benchmarks) for Suites 9–12: **Popular Place Shorthands & Metro Codes** (`95.9%`, `100%` IATA hub guard), **GeoCorpora** (`57.5%` Acc@161 km across 2,864 tweets), **ACL 2018 Toponym Corpora** (`GeoVirus` `66.4%`, `TR-News` `53.2%`, `LGL` `50.2%`, `WikToR` `17.4%` context-free), and **Pelias Portable Acceptance** (`51.8%` overall, `60.8%` search).

## 3-Minute Migration Recipes

<!-- tabs -->
### From Google Places Autocomplete
Replace the billed Google Maps Places script + session token management with `<texspace-address-input>` (or `<TexspaceAddressInput />` in React):

```html
<!-- Before: Google Maps Places JS SDK + API key + per-session billing -->
<!-- <script src="https://maps.googleapis.com/maps/api/js?key=AIza...&libraries=places"></script> -->

<!-- After: Zero API keys, $0/mo, zero PII uploaded, auto-fills sibling <form> fields -->
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>

<form>
  <texspace-address-input name="address1" verify placeholder="Shipping address..."></texspace-address-input>
  <input name="address2" autocomplete="shipping address-line2" placeholder="Apt / Suite" />
  <input name="city" autocomplete="shipping address-level2" placeholder="City" />
  <input name="state" autocomplete="shipping address-level1" placeholder="State" />
  <input name="zip" autocomplete="shipping postal-code" placeholder="Postal code" />
  <input name="country" autocomplete="shipping country-name" placeholder="Country" />
</form>
```

### From Mapbox Search JS / GL Geocoder
Swap `MapboxGeocoder` for `TexspaceControl` on any MapLibre GL JS map (zero external CSS required):

```ts
// Before: Mapbox GL JS + MapboxGeocoder (billed per map load + billed per search)
// map.addControl(new MapboxGeocoder({ accessToken: mapboxgl.accessToken, mapboxgl }));

// After: MapLibre GL JS + TexspaceControl ($0/mo, viewport-biased, click-to-reverse)
import maplibregl from "maplibre-gl";
import { TexspaceControl } from "texspace/maplibre";

map.addControl(
  new TexspaceControl("https://shards.texspace.dev/txg/v4", {
    maplibre: maplibregl,
    reverseOnClick: true,
  }),
  "top-left"
);
```

### From Pelias / Geocode Earth
`texspace serve` implements the **Pelias GeoJSON v1 contract** (`/v1/search`, `/v1/search/structured`, `/v1/autocomplete`, `/v1/reverse`), so existing Pelias clients switch by changing a single base URL:

```bash
# 1. Pull regional or planet TXG v4 shards (~17.9 GB total vs. 18–48 hr Elasticsearch build)
texspace pull planet --with-geoip -o /var/lib/texspace

# 2. Start single-binary zero-SQLite mmap server (4–16 GB RAM vs. 64–128 GB Elasticsearch cluster)
texspace serve --db /var/lib/texspace --port 4000

# 3. Point existing Pelias client at your new base URL
curl "http://localhost:4000/v1/search?text=10+Downing+Street+London&size=5"
# Optional: append &format=compact to cut payload size by ~70%
```

### From Nominatim or PostGIS PIP
Replace multi-day PostgreSQL/Nominatim imports and PostGIS delivery-zone tables with static files or single-binary shards:

```bash
# Pack your PostGIS GeoJSON delivery zones / territories once into a static file
texspace pack-layer -i territories.geojson --name territories --id-prop zone_id -o territories.txg

# Upload territories.txg to S3/R2, then enrich coordinates in parallel (zero PostGIS server)
```

```ts
import { Texspace } from "texspace";
const geo = await Texspace.open("https://shards.texspace.dev/txg/v4");
const res = await geo.enrich(37.43296, -122.1291, {
  reverse: true,
  timezone: true,
  layers: ["https://cdn.example.com/territories.txg"],
});
```
<!-- /tabs -->

## Security, Privacy & Legal FAQ

### Can we legally store geocoded coordinates permanently in our database?

**Yes.** Unlike Google Maps Platform (§3.2.3(a)) and standard Mapbox plans, `texspace` imposes zero restrictions on storing or caching coordinates, standardized addresses, parcel APNs, or timezones in your own database or data warehouse:

- **Source code:** [MIT License](../../LICENSE) — permissive commercial use with zero copyleft requirements.
- **Open data & ODbL clarity:** Pre-built shards combine Overture Maps (`CDLA-Permissive-2.0` / `ODbL-1.0`), OpenStreetMap (`ODbL-1.0`), Wikidata (`CC0`), and Public Domain national address registries (USDOT NAD, StatCan, G-NAF, Cadastre Etalab). Under the official **OpenStreetMap Foundation Geocoding Guideline**, geocoding outputs (coordinates linked to your own customer or order records) constitute a **Collective Database / Produced Work** — storing geocoded results in your proprietary database does **not** trigger ODbL share-alike obligations on your customer data.
- **Required attribution:** Include a standard data attribution line on maps or about/credits pages (see [`ATTRIBUTION.md`](../../ATTRIBUTION.md)):

```text
Geocoding powered by texspace. Data © OpenStreetMap contributors (ODbL), Overture Maps Foundation, and public civic address registries.
```

### Does any customer PII leave the browser or our VPC?

**No — verifiable in DevTools.**

- **Serverless browser / edge mode:** Your customer's street address, apartment number, or CSV row is tokenized and matched strictly inside local WebAssembly RAM. The browser only fetches anonymous `16–32 KB` compressed byte slices (`HTTP 206 Partial Content`) from static `.txg` archives — **no street address, customer name, or search string ever appears in any URL, query parameter, header, or request body**.
- **Self-hosted / DuckDB / Mobile mode:** Runs 100% locally inside your VPC, data warehouse, or on-device storage with zero outbound calls.

### Should we depend on `shards.texspace.dev` in production, or host the files ourselves?

- **Prototypes, dev environments & low/medium traffic:** `https://shards.texspace.dev/txg/v4` is free, CORS-enabled, and cached on Cloudflare's global edge network.
- **High-volume or SLA-critical production (recommended):** Mirror the immutable **18 GB** static files into your own AWS S3, Cloudflare R2, or GCS bucket (or pull just the single state/country shard you need — e.g. `us_ca.txg` is ~350 MB, `343 MB` shard / `0.35 GB` with `tz.txg`). On Cloudflare R2, hosting the entire planet costs **~$0.27/month** with **$0 egress fees**, completely under your own AWS/Cloudflare account, IAM policies, and uptime SLA. See [Hosting, Caching & Self-Hosting](deployment-and-self-hosting.md) for exact CORS headers and Cloudflare Worker R2 bindings.

### How fresh is the geographic data?

- **Monthly planet releases:** Updated `.txg` v4 shards are published monthly with SHA-256 manifests (`texspace update --db <dir>` performs incremental atomic upgrades).
- **Minutely live OpenStreetMap sync (self-hosted):** Run `texspace serve --db <dir> --osm-sync minute` to stream official OpenStreetMap `.osc.gz` diffs with zero-downtime hot reload.
- **Instant private additions:** Add newly built subdivisions, private depots, or temporary venues immediately via `geo.mountGeoJSON()` or `texspace pack-overlay`.

## Honest Tradeoffs: When to Use `texspace` vs. Commercial APIs

We want you to adopt `texspace` where it genuinely wins:

- **Where `texspace` excels:** Street addresses, rooftop & cadastral parcel precision, checkout autofill & verification, private store/warehouse locators, custom territory point-in-polygon enrichment, private HIPAA/GDPR batch CSV & DuckDB pipelines, AI agent grounding, offline iOS/Android mobile apps, and low-RAM self-hosting.
- **Where Google Maps / Foursquare / Mapbox still lead:** Long-tail commercial business directories (small-business phone numbers, user star ratings, photos, real-time restaurant opening hours, and newly opened storefronts not yet mapped in Overture/OSM). If your product is a Yelp-style restaurant review finder, pair a commercial POI directory with `texspace` for address/territory workloads.

## Next Steps

- [5-Minute Quickstart](../quickstart.md) — Test `texspace` against your own addresses right now.
- [Hosting, Caching & Self-Hosting](deployment-and-self-hosting.md) — Mirror to your own S3/R2 bucket or deploy `texspace serve` in Docker/systemd.
- [Checkout & Address Verification](../use-cases/checkout-autocomplete.md) — Includes an interactive Google Places / Mapbox monthly cost calculator at [texspace.dev/checkout](https://texspace.dev/checkout).
