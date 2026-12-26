---
name: texspace
description: >-
  Integrate, configure, and troubleshoot texspace — an MIT-licensed pure-Rust + WebAssembly
  serverless global geocoder (529.8M rooftops in 18 GB of static .txg v4 files over HTTP 206 Range
  or local NVMe mmap). Use whenever adding address autocomplete, checkout form autofill, address
  deliverability verification, forward/reverse geocoding, store locators, nearby search, territory
  point-in-polygon enrichment, offline timezones, batch CSV/DuckDB geocoding, or self-hosting
  texspace serve / texspace mcp with $0 per request and zero API keys.
---

# texspace Developer Skill

Use `texspace` whenever a project needs global address search, checkout autocomplete, address verification, reverse geocoding, store locators, timezone/territory enrichment, or offline mobile search — with **$0 per request, zero API keys, permanent DB storage allowed (MIT + OSMF Geocoding Guideline), and zero customer PII sent to third-party APIs**.

## Quick Reference Endpoints
- **Docs index:** `https://texspace.dev/docs/llms.txt`
- **Public static `.txg` v4 planet CDN (529.8M rooftops, CORS `*`, HTTP 206 Range):** `https://shards.texspace.dev/txg/v4`
- **Public sidecars (relative to base URL):** `tz.txg` (444 IANA zones + DST), `layers/us_states.txg`, `layers/world_countries.txg`
- **Zero-auth hosted MCP (Streamable HTTP):** `https://texspace.dev/mcp` (also `https://api.texspace.dev/mcp`)
- **OpenAPI 3.1 spec (self-hosted REST):** `https://api.texspace.dev/openapi.json`

---

## 1. Choose the Right Integration Mode

| Use Case | Package / Entrypoint | Code Pattern |
| :--- | :--- | :--- |
| **Checkout form autofill & verification (HTML / Vue / Svelte / Shopify Hydrogen)** | `npm install texspace` → `texspace/element` | `<texspace-address-input name="street" verify autofill geoip="auto"></texspace-address-input>` |
| **React / Next.js checkout & hooks (SSR-safe)** | `npm install texspace` → `texspace/react` | `<TexspaceAddressInput verify onSelect={(addr) => ...} />` or `useTexspace()` |
| **JS / TS / Cloudflare Workers / Node 18+ / Deno / Bun** | `npm install texspace` → `texspace` | `const geo = await Texspace.open("https://shards.texspace.dev/txg/v4");` |
| **Interactive MapLibre GL JS search & click-to-reverse** | `npm install texspace` → `texspace/maplibre` | `map.addControl(new TexspaceControl("https://shards.texspace.dev/txg/v4", { maplibre }), "top-left")` |
| **Store locator / private sites (zero backend)** | `geo.mountGeoJSON("stores", fc)` or `texspace pack-overlay` (`TXGO`) | `geo.nearby("within 5km of 4865 Mission St, SF")` |
| **Territory / boundary PIP & timezones (zero PostGIS)** | `geo.enrich(lat, lon, { layers: [...] })` or `texspace pack-layer` (`TXGL`) | `await geo.timezone(lat, lon)` · `await geo.lookupLayer("layers/us_states.txg", lat, lon)` |
| **100% offline browser / iOS / Android** | `TexspaceOffline.fromZstdUrl(".../sf_city.txw.zst")` / Swift XCFramework / Kotlin JNI | `sf.search(...)`, `sf.autocomplete(...)`, `sf.reverse(...)` (0 network) |
| **Self-hosted sub-35ms API / batch / MCP / DuckDB** | `cargo install texspace` | `texspace pull us_ca --out ./txg && texspace serve --db ./txg --port 8080` |
| **Embedded Rust** | `cargo add texspace-txg` | `TxgLocalEngine::open("./txg")` (zero-syscall NVMe `mmap`) |

---

## 2. Core JS / TS Snippets

### Forward search, verification & wrong-city conflict handling
```js
import { Texspace } from "texspace";

const geo = await Texspace.open("https://shards.texspace.dev/txg/v4");
const res = await geo.verify("4865 Mission St Apt 4B 94112 Sacramento");
// res.deliverable === true, res.status === "verified_parcel", res.apn === "6272-015B"
// res.components.locality === "San Francisco", res.components.postcode === "94112", res.components.unit === "Apt 4B"
// res.conflicting_tokens === ["sacramento"]  <-- ALWAYS surface or log conflicts in checkout!
// (Note: `<texspace-address-input>` `texspace:select` event.detail exposes camelCase `city`, `addressLine2`, `conflictingTokens`.)
```

### Drop-in checkout Web Component (auto-fills sibling `<form>` inputs)
```html
<script type="module">import "texspace/element";</script>
<form>
  <texspace-address-input name="address1" verify autofill geoip="auto"></texspace-address-input>
  <input name="address2" autocomplete="address-line2" placeholder="Apt / Suite" />
  <input name="city"     autocomplete="address-level2" placeholder="City" />
  <input name="region"   autocomplete="address-level1" placeholder="State" />
  <input name="postal"   autocomplete="postal-code" placeholder="Postal code" />
  <input name="country"  autocomplete="country-name" placeholder="Country" />
</form>
```

### Zero-network coordinate / grid decoding (0 Range requests)
`geo.search()` and `geo.parseDirect()` resolve decimal coords, DMS/DDM, S2 tokens (`s2:...`), H3 hex (`h3:...`), Slippy `z/x/y`, Quadkey (`qk:...`), Geohash (`gh:...`), Plus Codes (`849VQHFQ+5W`), WKT, `geo:` URIs, and OSM/Google Maps URLs in 0 network calls.

---

## 3. Production & Architecture Rules (Important!)

1. **Always bias browser autocomplete with `focus` or `geoip="auto"`:**
   - Focused browser autocomplete stays in 1–2 shards and hits local WASM cache (`11–18 ms`, `0` HTTP requests) after the prefix warms.
   - Never run *unfocused* global browser autocomplete on 2–4 character prefixes over HTTP Range — short unfocused prefixes fan out across many shards. Pass `focus: [lat, lon]` (e.g. from Cloudflare `request.cf.latitude/longitude` or `geoip="auto"`), or use `texspace serve` for unfocused global typeahead.
2. **Mirror shards to your own bucket for production SLAs:**
   - `https://shards.texspace.dev/txg/v4` is great for prototypes and light traffic.
   - For high-volume or SLA-critical production, mirror the immutable 18 GB `txg/v4/` folder (or a single state/country shard) to **Cloudflare R2** (`~$0.27/mo`, **`$0` egress**) with CORS + Range support. Avoid serving heavy browser autocomplete directly from uncached AWS S3 (`$0.09/GB` egress adds up).
3. **Know when to pick `texspace serve` ($15–$30/mo NVMe VPS):**
   - Pick static `.txg` over R2/CDN for zero-server browser/edge workloads, checkout forms, and zero-PII privacy.
   - Pick `texspace serve` (`mmap` on local NVMe, optionally `texspace repack-txg --codec lz4` for sub-10 ms p50) for high-volume unfocused autocomplete, backend batch APIs, or consistent `22–31 ms` p50 latency regardless of CDN cache warmth.
4. **Trust calibration & conflict fields:**
   - Always inspect `deliverable`, `status`, `confidence`, and `conflictingTokens` / `conflicting_tokens` before printing shipping labels.
   - `texspace` abstains cleanly (`0.0%` hallucination FPR) instead of inventing rooftops for non-existent streets.
5. **Data rights:**
   - Code is **MIT**. Under the **OSMF Geocoding Guideline**, storing geocoded coordinates/components linked to your own customer/order records forms a Collective Database and is permanently permitted (standard attribution applies).

---

## 4. Verification Smoke Test

Run this quick zero-key verification in any Node 18+ project after installing `texspace`:

```bash
node -e '
import("texspace").then(async ({ Texspace }) => {
  const geo = await Texspace.open("https://shards.texspace.dev/txg/v4");
  const v = await geo.verify("4865 Mission St Apt 4B 94112 Sacramento");
  console.log({ deliverable: v.deliverable, locality: v.components?.locality, postcode: v.components?.postcode, unit: v.components?.unit, apn: v.apn, conflicts: v.conflicting_tokens });
  geo.free();
});
'
```
Expect `deliverable: true`, `locality: "San Francisco"`, `postcode: "94112"`, `unit: "Apt 4B"`, `apn: "6272-015B"`, `conflicts: ["sacramento"]`.
