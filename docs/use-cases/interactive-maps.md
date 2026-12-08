---
title: Interactive Maps & Location Search
description: Add a global search bar, boundary highlighting, and click-to-reverse geocoding to any MapLibre GL JS map in 3 lines — hosted statically for $0/mo.
eyebrow: Use Case · Maps & Visualization
section: use-cases
order: 3
replaces: Mapbox Search JS, Google Maps Places Search Box
demo_url: https://nside.github.io/texspace/
demo_label: Open Serverless MapLibre Prototype
---

# Interactive Maps & Location Search

> [!TIP]
> **Working Prototype:** Launch the 100% serverless MapLibre GL + vector tiles prototype hosted on GitHub Pages at **[nside.github.io/texspace](https://nside.github.io/texspace/)** (or the full search workbench at **[texspace.dev/demo](https://texspace.dev/demo)**).

Putting a reliable search bar onto an interactive web map usually ties you to a metered platform: you pay per map load, pay again per autocomplete session, and pay again every time a user clicks the map to inspect an address.

With `texspace/maplibre`, you add a drop-in search control directly to any **MapLibre GL JS** map in three lines of code. Pair it with free vector tiles (like OpenFreeMap or your own static map tiles) and you can deploy a complete worldwide interactive map with 529.8M searchable addresses on GitHub Pages, Vercel, Netlify, or Cloudflare Pages for **$0/mo**.

## What this solves

- **3-line MapLibre integration:** Zero external CSS files to bundle, automatic light/dark theming, and keyboard navigation built in.
- **Viewport-aware search:** Automatically biases suggestions toward the area currently visible on the map, so searching `"Market St"` shows San Francisco when you're viewing California and Philadelphia when you're viewing Pennsylvania.
- **Click-to-reverse geocoding:** Enable `reverseOnClick: true` to turn any click on the map into an instant street address, rooftop, or landmark lookup.
- **Automatic framing & boundary polygons:** Selecting a city, state, country, or postal code smoothly fits the map to its bounding box and can draw its boundary polygon right onto the map.

## Quick Example (3 Lines)

<!-- tabs -->
### JavaScript / TypeScript (Bundler)
```ts
import maplibregl from "maplibre-gl";
import "maplibre-gl/dist/maplibre-gl.css";
import { TexspaceControl } from "texspace/maplibre";

const map = new maplibregl.Map({
  container: "map",
  style: "https://tiles.openfreemap.org/styles/liberty",
  center: [-122.4194, 37.7749],
  zoom: 12,
});

const geocoder = new TexspaceControl("https://shards.texspace.dev/txg/v4", {
  maplibre: maplibregl,
  placeholder: "Search any address, landmark, or coordinate...",
  proximity: true,
  reverseOnClick: true,
  theme: "auto",
  onSelect: (hit) => {
    console.log("Selected:", hit.label, hit.lat, hit.lon);
  },
  onReverse: (rev) => {
    console.log("Clicked address:", rev.results[0]?.label);
  },
});

map.addControl(geocoder, "top-left");
```

### Plain HTML (CDN, Zero Build Step)
```html
<link rel="stylesheet" href="https://unpkg.com/maplibre-gl@4.7.1/dist/maplibre-gl.css" />
<script src="https://unpkg.com/maplibre-gl@4.7.1/dist/maplibre-gl.js"></script>

<div id="map" style="width:100%; height:100vh;"></div>

<script type="module">
  import { TexspaceControl } from "https://cdn.jsdelivr.net/npm/texspace/maplibre.js";

  const map = new maplibregl.Map({
    container: "map",
    style: "https://tiles.openfreemap.org/styles/liberty",
    center: [-122.4194, 37.7749],
    zoom: 12,
  });

  map.addControl(
    new TexspaceControl("https://shards.texspace.dev/txg/v4", { reverseOnClick: true }),
    "top-left"
  );
</script>
```
<!-- /tabs -->

> [!TIP]
> Try the live zero-server MapLibre + OpenFreeMap demo hosted directly on GitHub Pages at [nside.github.io/texspace](https://nside.github.io/texspace/).

## Control Options

| Option | Default | Description |
|---|---|---|
| `placeholder` | `"Search any address or place..."` | Placeholder shown in the search input. |
| `limit` | `5` | Maximum number of suggestions per search. |
| `proximity` | `true` | Biases results toward the current map center. |
| `flyTo` | `true` | Smoothly flies or fits bounds to the selected location. |
| `zoom` | `16` | Target zoom level for rooftop and street hits. |
| `marker` | `true` | Drops a MapLibre marker at the selected coordinate. |
| `maplibre` | `window.maplibregl` | Pass your imported `maplibregl` module when using Vite, Webpack, or Next.js. |
| `reverseOnClick` | `false` | Reverse-geocodes whenever the user clicks anywhere on the map. |
| `theme` | `"auto"` | `"auto"`, `"light"`, or `"dark"`. |
| `prefetch` | `true` | Pre-warms the local region on map load so the first search feels instant. |
| `openOptions` | `{}` | Extra options passed to `Texspace.open()` (e.g., private `overlays`). |
| `onSelect` / `onReverse` / `onResults` / `onError` | — | Event callbacks for integrating with your own sidebar or Inspector panel. |

## Drawing Boundary Polygons & Sharing One Client

If you also want to highlight territory polygons (for example from `geo.lookupLayer()` or `geo.enrich()`) or share the same cache with custom map interactions, access the underlying client via `geocoder.getClient()`:

```ts
const client = await geocoder.getClient();

// Highlight the clicked state or custom territory polygon directly on the map
const state = await client.lookupLayer("layers/us_states.txg", 37.72047, -122.43765, {
  includeGeometry: true,
});
if (state.matches[0]?.geometry) {
  geocoder.setOverlay(state.matches[0].geometry);
}
```

## Keeping Interactive Demos Instant with Background Warming

For public maps with featured demo buttons or common cities, call `client.warm()` after mount. It quietly pre-fetches sample queries during idle time, pauses automatically whenever the user starts typing, and skips itself on slow or Save-Data mobile connections:

```ts
const client = await geocoder.getClient();
client.warm(["10 Downing Street, London, SW1A 2AA", "4865 Mission St, San Francisco, CA 94112"]);
```

## Go Deeper

- [Territory & Data Enrichment](territory-enrichment.md) — Show timezone, state, country, or custom delivery zones on map click.
- [Store Locators & Nearby Search](store-locators.md) — Add your private locations to the map's search control.
- [JavaScript & TypeScript SDK Reference](../reference/js-sdk.md) — Full `TexspaceControl` methods and types.
