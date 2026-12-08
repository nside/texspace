# 100% Serverless Map + Planet Geocoder (`MapLibre GL` + `texspace/maplibre`)

A single static HTML file that gives you a global vector map + **529.8M-rooftop planet geocoder** (autocomplete, forward search, and click-to-reverse) with **zero API keys and zero backend servers**.

## 3-Line Integration

```bash
npm install texspace maplibre-gl
```

```js
import maplibregl from "maplibre-gl";
import { TexspaceControl } from "texspace/maplibre";

const map = new maplibregl.Map({
  container: "map",
  style: "https://tiles.openfreemap.org/styles/liberty", // or Protomaps PMTiles
  center: [-122.4194, 37.7749],
  zoom: 12,
});

map.addControl(
  new TexspaceControl("https://shards.texspace.dev/txg/v4", {
    maplibre: maplibregl,
    reverseOnClick: true,
  }),
  "top-left"
);
```

## Run the Standalone Example

Open [index.html](index.html) via any static server (e.g. `npx serve .` or `python3 -m http.server`). It pre-warms `router.txg` and the viewport's regional shard on mount, caches immutable `.txg` byte ranges in the browser `Cache API` across reloads, and queries all 128 global shards directly over Cloudflare Edge `HTTP/2 206 Partial Content`.
