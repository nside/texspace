# Product Use Cases & Solution Blueprints

See how engineering teams use `texspace` to replace billed geocoding APIs, PostGIS servers, and Places autocomplete widgets with zero-server static files or sub-2ms embedded indexes.

---

## 1. E-Commerce Checkout & Shipping Verification

**Replaces:** Google Places Autocomplete ($2.83–$17 / 1,000 sessions), Loqate, Smarty, Lob  
**Why `texspace`:** `$0/mo`, zero API keys in frontend code, automatic `<form>` autofill, catches typos & wrong-city mismatches before shipment, and **never uploads customer PII to a third-party server**.

### Drop-In Checkout Form (HTML or React)

```tsx
import { TexspaceAddressInput, type TexspaceAddressDetail } from "texspace/react";

export function ShippingStep({ onVerified }: { onVerified: (a: TexspaceAddressDetail) => void }) {
  return (
    <form>
      <TexspaceAddressInput
        verify
        geoip={true}
        theme="auto"
        placeholder="Start typing your shipping address..."
        onSelect={(addr) => {
          // addr.deliverable -> true for parcel / rooftop / interpolated house numbers
          // addr.conflictingTokens -> e.g. ["oakland"] if ZIP 94112 disagrees with typed city
          onVerified(addr);
        }}
      />
      <input name="apt" autoComplete="shipping address-line2" placeholder="Apt / Suite" />
      <input name="city" autoComplete="shipping address-level2" placeholder="City" />
      <input name="state" autoComplete="shipping address-level1" placeholder="State" />
      <input name="zip" autoComplete="shipping postal-code" placeholder="Postal code" />
      <input name="country" autoComplete="shipping country-name" placeholder="Country" />
    </form>
  );
}
```

- **Live demo:** [texspace.dev/checkout](https://texspace.dev/checkout)
- **Next:** [Checkout UI, React & MapLibre Guide](guides/checkout-and-ui.md)

---

## 2. Store Locators, Logistics & Delivery Dispatch

**Replaces:** Algolia GeoSearch, Mapbox Search Box, custom Elasticsearch/PostGIS store-finder backends  
**Why `texspace`:** Keep your private store, warehouse, or EV charger catalog in your own browser RAM or S3/R2 bucket — search both global customer addresses and your private sites in one query, and calculate nearest depots with distance & compass bearing.

### Find the Nearest Warehouses or Stores to Any Customer Address

```ts
import { Texspace } from "texspace";

// Option A: Mount a static private catalog hosted on your own bucket (`texspace pack-overlay`)
const geo = await Texspace.open("https://shards.texspace.dev/txg/v2", {
  overlays: ["https://cdn.example.com/overlays/acme_depots.txg"],
});

// Option B: Or mount a GeoJSON FeatureCollection straight into browser RAM (zero CLI)
geo.mountGeoJSON("acme", myStoreFeatureCollection);

// Customer types an address (even with a typo) -> find closest warehouses within 5 km
const nearest = await geo.nearby(
  "warehouses within 5km of 4865 Mision St, San Francisco, CA 94112",
  { limit: 5 }
);

for (const depot of nearest.results) {
  console.log(`${depot.name} — ${depot.distance_m}m @ ${depot.bearing_deg}°`, depot.properties);
}
```

- **Next:** [Private Overlays & Nearby Search Guide](guides/private-overlays-and-nearby.md)

---

## 3. Interactive Maps & Location Search

**Replaces:** Mapbox Geocoder + Mapbox Vector Tiles billing, Google Maps Platform JS API  
**Why `texspace`:** Pair MapLibre GL JS + OpenFreeMap/PMTiles with `TexspaceControl` to host a complete global vector map + 450M-rooftop geocoder on GitHub Pages, Vercel, or Cloudflare Pages for `$0/mo`.

```ts
import maplibregl from "maplibre-gl";
import { TexspaceControl } from "texspace/maplibre";

const map = new maplibregl.Map({
  container: "map",
  style: "https://tiles.openfreemap.org/styles/liberty",
  center: [-122.4194, 37.7749],
  zoom: 12,
});

map.addControl(
  new TexspaceControl("https://shards.texspace.dev/txg/v2", {
    maplibre: maplibregl,
    proximity: true,
    reverseOnClick: true,
  }),
  "top-left"
);
```

- **Live zero-server demo:** [nside.github.io/texspace](https://nside.github.io/texspace/)
- **Next:** [Checkout UI, React & MapLibre Guide](guides/checkout-and-ui.md#3-maplibre-gl-drop-in-control-texspacemaplibre)

---

## 4. Territory Assignment, Risk Scoring & Point-in-Polygon Enrichment

**Replaces:** Managed PostGIS databases, Carto, BigQuery GIS / Snowflake spatial join pipelines for real-time lookup  
**Why `texspace`:** Pack any GeoJSON polygon file — delivery zones, sales territories, Census tracts/FIPS, FEMA flood zones, tax or school districts — into one static `.txg` file and resolve reverse address + IANA timezone + polygon joins in parallel in 1–4 HTTP Range RTTs.

```bash
# Pack your territory GeoJSON once into a static HTTP-Range file
texspace pack-layer -i sales_territories.geojson --name territories --id-prop rep_id -o territories.txg
```

```ts
// Enrich any coordinate in parallel across address, timezone, spatial cells & custom polygons
const profile = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  layers: [
    "layers/us_states.txg",
    "layers/world_countries.txg",
    "https://cdn.example.com/layers/territories.txg",
  ],
});

console.log({
  address:   profile.reverse?.label,
  timezone:  profile.timezone?.tzid,                       // "America/Los_Angeles"
  state:     profile.layers?.us_states?.[0]?.id,           // "California"
  territory: profile.layers?.territories?.[0]?.properties, // { rep_id: "WEST-04", sla_mins: 20 }
});
```

- **Next:** [Serverless Spatial Joins Guide](guides/serverless-spatial-joins.md)

---

## 5. Private Batch Geocoding & Warehouse Analytics (Browser CSV, DuckDB, Python)

**Replaces:** Paid bulk CSV geocoding tools (with strict data-retention/storage bans under Google/Mapbox ToS)  
**Why `texspace`:** **MIT licensed** — store and cache geocoded coordinates permanently with zero vendor restrictions. Geocode sensitive customer/patient/insurance CSVs locally in the browser (`0 rows uploaded`) or at tens of thousands of rows/sec directly inside DuckDB SQL or Python.

### Browser Client-Side Batch (Zero Upload)

```ts
const report = await geo.batch(customerAddresses, {
  includeTimezone: true,
  onProgress: ({ completed, total }) => console.log(`${completed}/${total}`),
});
```

### Vectorized DuckDB SQL Pipeline

```sql
LOAD 'texspace.duckdb_extension';

SELECT id, address, g.label, g.lat, g.lon, g.match_level, g.confidence, g.apn
FROM (
  SELECT id, address, texspace_geocode('data/global', address) AS g
  FROM read_csv('customers.csv')
);
```

- **Live private CSV tool:** [texspace.dev/batch](https://texspace.dev/batch)
- **Next:** [Embedded SDKs Reference (DuckDB & Python)](reference/embedded-sdks.md)

---

## 6. AI Agents & Location-Aware Workflows (MCP + Compact JSON)

**Replaces:** Slow external geocoding tool calls burning thousands of context tokens on verbose GeoJSON  
**Why `texspace`:** Ships a native pure-Rust **stdio MCP server** (`texspace mcp`) with 9 read-only tools plus `?format=compact` REST output (~70% fewer tokens) and explicit `match_level`, `confidence`, and `conflicting_tokens` fields so agents know when to ask the user for clarification.

```json
{
  "mcpServers": {
    "texspace": {
      "command": "texspace",
      "args": ["mcp", "--db", "/path/to/texspace_data"]
    }
  }
}
```

- **Next:** [CLI, HTTP API & MCP Reference](reference/cli-and-http-api.md#3-model-context-protocol-mcp-server-texspace-mcp)

---

## 7. Offline Mobile, Field Apps & Air-Gapped Environments

**Replaces:** Online-only mobile location SDKs that break in basements, rural routes, or aircraft  
**Why `texspace`:** Ship native iOS (Swift / `XCFramework`) and Android (Kotlin / JNI) apps with 51 pre-built global metro packs (`5–35 MB` each, `~10 MB` RAM) or bundle a `951 KB` `.txw.zst` city pack in a PWA via `TexspaceOffline` for 100% air-gapped operation.

- **Next:** [Embedded SDKs Reference (iOS & Android)](reference/embedded-sdks.md#5-offline-mobile-sdks--ios-swift--android-kotlin-mobile) · [`TexspaceOffline`](reference/js-sdk.md#texspaceoffline-100-offline-txwzst-city-packs)
