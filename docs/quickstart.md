# Quickstart

Get planet-scale geocoding running in under 5 minutes — pick the path that fits your stack. All serverless paths query `https://shards.texspace.dev/txg/v2` directly via HTTP `206 Partial Content` Range requests with zero API keys and zero backend servers.

---

## Path 1: JavaScript / TypeScript (Browser, Workers, Node 18+, Deno, Bun)

Install the zero-dependency SDK (bundles pure-Rust WebAssembly):

```bash
npm install texspace
```

Run forward geocoding, typo-tolerant search, address verification, autocomplete, reverse geocoding, timezone lookup, spatial joins, and relational nearby search:

```ts
import { Texspace } from "texspace";

// Opens router.txg once (384 KiB probe) and caches immutable blocks in Cache API / LRU RAM
const geo = await Texspace.open("https://shards.texspace.dev/txg/v2");

// 1. Global forward search (handles typos like "4865 Mision St" or "10 Dwoning Street")
const search = await geo.search("10 Downing Street, London, SW1A 2AA");
console.log(search.results[0].label, search.results[0].lat, search.results[0].lon);

// 2. Address verification & deliverability grading (detects conflicting city tokens)
const verify = await geo.verify("4865 Mission St Apt 4B 94112 Oakland");
console.log(verify.status);             // "verified_parcel"
console.log(verify.deliverable);        // true
console.log(verify.apn);                // "6272-015B"
console.log(verify.conflicting_tokens); // ["oakland"]
console.log(verify.formatted_lines);    // ["4865 Mission Street Apt 4B", "San Francisco, CA 94112"]

// 3. Checkout typeahead autocomplete with UTF-8 highlight spans
const ac = await geo.autocomplete("2750 Mid", { focus: [37.4419, -122.1430], limit: 5 });
console.log(ac.results[0].label, ac.results[0].highlights);

// 4. Reverse geocoding + IANA timezone + custom polygon layers in parallel
const enriched = await geo.enrich(37.72047, -122.43765, {
  reverse: true,
  timezone: true,
  spatial: true,
  layers: ["layers/us_states.txg", "layers/world_countries.txg"],
});
console.log(enriched.timezone?.tzid);                  // "America/Los_Angeles"
console.log(enriched.layers?.us_states?.[0]?.id);      // "California"
console.log(enriched.layers?.world_countries?.[0]?.id); // "United States"

// 5. Relational nearby search (planet POIs + mounted private overlays)
const near = await geo.nearby("stations within 2km of 10 Downing Street, London", { limit: 5 });
console.log(near.results.map((r) => `${r.name} (${r.distance_m}m)`));

geo.free();
```

### Warm Up the First Query

Call `geo.prefetch(lat, lon)` on page mount so `router.txg` and the user's regional shard root are already cached before the first keystroke:

```ts
await geo.prefetch(37.7749, -122.4194); // warms router.txg + shards/us_ca.txg root
```

---

## Path 2: Drop-in Checkout Address Autocomplete (`<texspace-address-input>`)

### Plain HTML / Shopify / Rails / Django / Astro

Zero build step required — sibling `<input>` elements with standard HTML `autocomplete` attributes are automatically populated on selection:

```html
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>

<form id="shipping-form">
  <texspace-address-input
    name="street"
    verify
    placeholder="Start typing your shipping address..."
  ></texspace-address-input>

  <input name="apt" autocomplete="address-line2" placeholder="Apt / Suite" />
  <input name="city" autocomplete="address-level2" placeholder="City" />
  <input name="state" autocomplete="address-level1" placeholder="State / Region" />
  <input name="zip" autocomplete="postal-code" placeholder="Postal code" />
  <input name="country" autocomplete="country-name" placeholder="Country" />
</form>

<script>
  document.querySelector("texspace-address-input").addEventListener("texspace:select", (e) => {
    const { addressLine1, city, region, postcode, lat, lon, deliverable, apn } = e.detail;
    console.log({ addressLine1, city, region, postcode, lat, lon, deliverable, apn });
  });
</script>
```

### React / Next.js (SSR-Safe)

```tsx
import { TexspaceAddressInput, type TexspaceAddressDetail } from "texspace/react";

export function CheckoutAddress() {
  const handleSelect = (addr: TexspaceAddressDetail) => {
    console.log(addr.addressLine1, addr.city, addr.postcode, addr.deliverable);
  };

  return (
    <form>
      <TexspaceAddressInput
        verify
        theme="auto"
        placeholder="Shipping address..."
        onSelect={handleSelect}
      />
      <input name="apt" autoComplete="address-line2" />
      <input name="city" autoComplete="address-level2" />
      <input name="state" autoComplete="address-level1" />
      <input name="zip" autoComplete="postal-code" />
      <input name="country" autoComplete="country-name" />
    </form>
  );
}
```

See the full [Checkout UI, React & MapLibre Guide](guides/checkout-and-ui.md) for theming, GeoIP focus control, custom events, and the `useTexspace()` hook.

---

## Path 3: Serverless MapLibre GL + PMTiles Map

Drop a full planet geocoder with click-to-reverse onto any MapLibre GL JS map in 3 lines:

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
    reverseOnClick: true,
  }),
  "top-left"
);
```

---

## Path 4: Rust CLI (Zero Local Download)

Install from crates.io (or download a pre-built binary from [GitHub Releases](https://github.com/nside/texspace/releases)):

```bash
cargo install texspace
```

Query the live 8.8 GB planet archive directly over HTTPS `206 Partial Content`:

```bash
# Forward search (handles typos)
texspace txg --txg https://shards.texspace.dev/txg/v2 --mode search "4865 Mision St, San Francisco, CA 94112"

# Address verification
texspace txg --txg https://shards.texspace.dev/txg/v2 --mode verify "4865 Mission St Apt 4B 94112 Oakland"

# Parallel enrich (reverse + IANA timezone + US States + World Countries polygon layers)
texspace txg --txg https://shards.texspace.dev/txg/v2 --mode enrich \
  --lat 37.72047 --lon -122.43765 \
  --layers layers/us_states.txg,layers/world_countries.txg

# Natural-language relational nearby search
texspace txg --txg https://shards.texspace.dev/txg/v2 --mode nearby \
  "stations within 2km of 10 Downing Street, London" --limit 5
```

---

## Path 5: Self-Hosted Local API Server & Sub-2ms SQLite Shards

When you want sub-2ms local latency, high-throughput `/v1/batch`, offline GeoIP, or an MCP server for AI agents:

```bash
# Pull one regional shard (e.g. California) with buildings, parcels, GeoIP & timezone
texspace pull us_ca --with-buildings --with-parcels --with-geoip --with-tz --out data/us_ca

# Or pull the entire 128-shard planet
texspace pull planet --with-all --out data/planet

# Start the Pelias-compatible + compact JSON HTTP server (with OpenAPI 3.1 & /llms.txt)
texspace serve --db data/us_ca --port 4000
```

Test it:

```bash
curl "http://127.0.0.1:4000/v1/search?text=2750+Middlefield+Rd,+Palo+Alto&format=compact"
curl "http://127.0.0.1:4000/v1/verify?text=4865+Mission+St+Apt+4B+94112+Oakland"
curl "http://127.0.0.1:4000/v1/timezone?lat=37.7749&lon=-122.4194"
```

---

## Next Steps

- [Serverless Spatial Joins (`TXGL` & `enrich()`)](guides/serverless-spatial-joins.md) — Pack your own GeoJSON polygons into static HTTP-Range files.
- [Private Overlays (`TXGO` & `mountGeoJSON`) & Nearby Search](guides/private-overlays-and-nearby.md) — Fuse your business locations into search and proximity queries.
- [JavaScript & TypeScript SDK Reference](reference/js-sdk.md) — Complete API & TypeScript contract.
- [CLI, HTTP API & MCP Reference](reference/cli-and-http-api.md) — Every flag, endpoint, and MCP tool.
