# Private Overlays (`TXGO`, `mountGeoJSON`) & Serverless Nearby Search

Real applications rarely search only public streets and cities — they need to fuse **private locations** (retail stores, warehouses, EV chargers, fiber hubs, clinics, job sites) into the exact same search box and answer proximity questions like `"warehouses within 5km of 4865 Mission St, San Francisco"` without sending private datasets to third-party APIs.

`texspace` gives you two serverless ways to mount private datasets — both automatically fuse into `search()`, `autocomplete()`, `reverse()`, and `nearby()`:

1. **Zero-CLI In-Memory Mounts (`mountGeoJSON` / `mountOverlay`)** — instant browser/Worker RAM mounting for up to ~50,000 ephemeral or per-tenant sites (0 CLI steps, 0 network RTTs).
2. **Static HTTP-Range `TXGO` Archives (`pack-overlay`)** — S2 Hilbert-clustered static `.txg` files for large private catalogs hosted on your own S3/R2 bucket (`overlays: ["https://cdn.example.com/stores.txg"]`).

---

## Option A: Instant In-Memory Mounts (`mountGeoJSON` / `mountOverlay`)

Pass any GeoJSON `FeatureCollection` (object or string) directly to `geo.mountGeoJSON(name, fc)` — features can be `Point`, `Polygon`, `MultiPolygon`, or `LineString` (centroids are computed automatically for non-point geometries, and all `properties` are preserved verbatim):

```ts
import { Texspace } from "texspace";

const geo = await Texspace.open("https://shards.texspace.dev/txg/v2");

const count = geo.mountGeoJSON("acme", {
  type: "FeatureCollection",
  features: [
    {
      type: "Feature",
      id: "WH-SF-01",
      properties: {
        name: "Acme Excelsior Fulfillment Center",
        category: "warehouse",
        address: "4850 Mission St, San Francisco, CA",
        dock_doors: 12,
        cold_storage: true,
      },
      geometry: { type: "Point", coordinates: [-122.4371, 37.7209] },
    },
    {
      type: "Feature",
      id: "EV-PA-02",
      properties: {
        name: "Acme Palo Alto Superhub",
        category: "charger",
        address: "2750 Middlefield Rd, Palo Alto, CA",
        stalls: 16,
        max_kw: 350,
      },
      geometry: { type: "Point", coordinates: [-122.1325, 37.4342] },
    },
  ],
});

console.log(`Mounted ${count} private sites in RAM`);

// 1. Search fuses your private sites with the 450M-rooftop planet archive
const hit = await geo.search("Acme Excelsior Fulfillment Center");
console.log(hit.results[0].shard_id);               // "overlay:acme"
console.log(hit.results[0].properties?.dock_doors); // 12

// 2. Autocomplete matches private sites immediately
const ac = await geo.autocomplete("Acme Palo");
console.log(ac.results[0].label, ac.results[0].highlights);

// 3. Reverse geocoding within 150m surfaces matching private sites
const rev = await geo.reverse(37.7209, -122.4371);

// 4. Unmount or replace cleanly (calling mountGeoJSON with the same name replaces it)
geo.unmountOverlay("acme");
```

You can also pass a plain array of site objects via `geo.mountOverlay(name, sites)`:

```ts
geo.mountOverlay("depots", [
  {
    id: "DEP-01",
    name: "North Bay Depot",
    category: "depot",
    address: "100 Harbor Way, San Rafael, CA",
    lat: 37.9735,
    lon: -122.5311,
    properties: { fleet_size: 42 },
  },
]);
```

---

## Option B: Static HTTP-Range `TXGO` Archives (`pack-overlay`)

For larger private location tables (10k–1M+ stores, chargers, towers, or parcels) that shouldn't be downloaded upfront as raw JSON, pack your CSV, TSV, GeoJSON, or `.geojsonl` into a single `TXGO` archive:

### Input CSV / TSV Columns

`pack-overlay` auto-detects column headers (case-insensitive):
- **Required:** `lat` / `latitude` / `y` and `lon` / `lng` / `longitude` / `x`
- **Recognized:** `name` / `title` / `label` / `store` / `site`, `id` / `store_id` / `site_id` / `code`, `category` / `type` / `kind` / `layer`, `address` / `addr` / `street` / `location`
- **All extra columns** are automatically preserved as JSON key-value pairs inside `hit.properties`.

Example `stores.csv`:

```csv
id,name,category,address,lat,lon,hours,chargers
WH-01,Acme Mission Warehouse,warehouse,"4850 Mission St, San Francisco, CA",37.7209,-122.4371,24/7,8
EV-02,Acme Palo Alto Superhub,charger,"2750 Middlefield Rd, Palo Alto, CA",37.4342,-122.1325,06:00-23:00,16
ST-03,Acme London Flagship,store,"12 Whitehall, London",51.5045,-0.1260,09:00-21:00,0
```

Pack into a static `.txg` file:

```bash
texspace pack-overlay \
  --input stores.csv \
  --name acme_stores \
  --description "Acme Corp global warehouses, stores, and chargers" \
  --out acme_stores.txg
```

### Mount Static `TXGO` Overlays in JS/TS or CLI

Static `TXGO` ranges fetch **in parallel** with `router.txg` and planet shards (zero extra serial RTTs):

```ts
// Mount at open time (supports both relative paths and cross-origin https:// URLs)
const geo = await Texspace.open("https://shards.texspace.dev/txg/v2", {
  overlays: ["https://cdn.example.com/overlays/acme_stores.txg"],
});

// Or add / clear dynamically at runtime
geo.addOverlay("https://cdn.example.com/overlays/partner_chargers.txg");
geo.clearOverlays();
```

CLI:

```bash
texspace txg \
  --txg https://shards.texspace.dev/txg/v2 \
  --overlays /path/to/acme_stores.txg \
  --mode search "Acme Palo Alto Superhub"
```

---

## Serverless Nearby & Relational Search (`geo.nearby()`)

`geo.nearby()` scans S2 Hilbert entity blocks across **both** the public planet archive (stations, parks, hospitals, landmarks, campuses, venues) **and** all mounted private overlays (`TXGO` + in-memory mounts), computing exact Haversine distances (`distance_m`) and compass bearings (`bearing_deg`, `0° = North`, `90° = East`).

### 1. Natural-Language Relational Queries

When `lat` / `lon` are omitted, `nearby()` parses distance expressions (`within 2km of`, `within 5 miles of`, `500m from`, `near`, `around`, `close to`), geocodes the anchor address/place, and scans the S2 cap around the resolved anchor:

```ts
// Find transit stations within 2 km of 10 Downing Street (planet archive)
const stations = await geo.nearby("stations within 2km of 10 Downing Street, London", {
  limit: 5,
});
console.log(stations.anchor_label); // "10 Downing Street, London, SW1A 2AB"
for (const hit of stations.results) {
  console.log(`${hit.name} — ${hit.distance_m}m @ ${hit.bearing_deg}° [${hit.shard_id}]`);
}

// Find your own mounted private warehouses within 2 km of a customer address!
const depots = await geo.nearby("warehouses within 2km of 4865 Mission St, San Francisco, CA 94112", {
  limit: 5,
});
console.log(depots.results[0]);
// {
//   name: "Acme Excelsior Fulfillment Center",
//   layer: "warehouse",
//   distance_m: 68.1,
//   bearing_deg: 45.4,
//   shard_id: "overlay:acme",
//   properties: { dock_doors: 12, cold_storage: true }
// }
```

### 2. Coordinate-Anchored Radius Search

Skip anchor geocoding entirely when you already have `(lat, lon)`:

```ts
// Search only your private overlay chargers within 10 km of Palo Alto (0 planet shard reads!)
const chargers = await geo.nearby({
  lat: 37.4342,
  lon: -122.1325,
  radius_m: 10_000,
  category: "charger",
  includePlanet: false,
  includeOverlays: true,
  limit: 10,
});
```

### Built-In Category Synonyms

Word-boundary token matching prevents false substring hits (e.g. `"train"` never matches `"training"`, `"ev"` never matches `"avenue"`), while automatically expanding common category terms:

| Query / Category | Expanded Terms |
|---|---|
| `station` / `stations` / `transit` / `metro` / `tube` | `station`, `underground`, `metro`, `subway`, `rail`, `train`, `bart`, `caltrain`, `gare`, `bahnhof`, `u-bahn`, `s-bahn`, `eki`, `terminal` |
| `hospital` / `hospitals` / `clinic` / `medical` | `hospital`, `medical`, `clinic`, `health`, `infirmary`, `center` |
| `park` / `parks` / `garden` | `park`, `garden`, `gardens`, `plaza`, `square`, `reserve`, `green` |
| `school` / `university` / `college` | `school`, `academy`, `college`, `university`, `campus`, `institute` |
| `hotel` / `hotels` / `lodging` | `hotel`, `inn`, `resort`, `hostel`, `suites`, `motel` |
| `airport` / `airports` | `airport`, `aeroport`, `aeropuerto`, `flughafen`, `international` |
| `coffee` / `cafe` / `cafes` | `coffee`, `cafe`, `café`, `espresso`, `roasters`, `starbucks`, `peet` |
| `warehouse` / `depot` / `hub` | `warehouse`, `depot`, `fulfillment`, `distribution`, `hub`, `logistics` |
| `charger` / `ev` / `supercharger` | `charger`, `charging`, `supercharger`, `ev` |
| `store` / `shop` / `retail` / `branch` | `store`, `shop`, `market`, `flagship`, `branch`, `retail` |

Any other custom word or category (e.g. `"pharmacy"`, `"museum"`, `"substation"`) matches directly on word boundaries and 6+ character stems.

### CLI Equivalent

```bash
texspace txg \
  --txg https://shards.texspace.dev/txg/v2 \
  --overlays acme_stores.txg \
  --mode nearby "warehouses within 2km of 4865 Mission St, San Francisco, CA 94112" \
  --limit 5
```

For the binary format of `TXGO`, see [TXG_SPEC.md §7](../../TXG_SPEC.md#7-archive-type-5-private-overlay-archive-txg-magic-txgo).
