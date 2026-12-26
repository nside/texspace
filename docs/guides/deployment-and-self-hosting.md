---
title: Hosting, Caching & Self-Hosting
description: Choose between the free public CDN, self-hosted S3/R2 buckets, zero-egress Cloudflare Workers, or a dedicated self-hosted server with Docker, systemd, and live OpenStreetMap sync.
eyebrow: Guide · Production Operations
section: guides
order: 4
demo_url: https://nside.github.io/texspace/
demo_label: Open Zero-Server Static Prototype
---

# Hosting, Caching & Self-Hosting

You can start shipping immediately against the free public CDN (`https://shards.texspace.dev/txg/v4`) with zero infrastructure to manage. When you need full data ownership, private VPC isolation, custom territories, or sub-2ms backend API latency, choose the hosting model that fits your team:

| Deployment Model | Infrastructure Needed | Typical Latency | Monthly Cost | Best For |
|---|---|---|---:|---|
| **1. Static Storage / CDN** | S3, Cloudflare R2, GCS, or GitHub Pages | `40–150 ms` warm | **~$0–$2/mo** | Checkout forms, MapLibre maps, store locators, client-side CSV |
| **2. Edge API (Cloudflare Workers)** | Worker + R2 bucket binding | `15–60 ms` | **~$5/mo** | Zero-egress global REST geocoding API at the edge |
| **3. Self-Hosted Server (`texspace serve`)** | Single NVMe VPS (4–16 GB RAM) | **`1–24 ms` p50** | **~$10–$35/mo** | High-throughput `/v1/batch`, offline GeoIP, AI MCP agents, strict VPCs |

---

## 1. Self-Hosting Static Files (S3, Cloudflare R2, GCS, Caddy)

All serverless data — the global planet archive, IANA timezones, custom territory layers (`pack-layer`), and private store catalogs (`pack-overlay`) — is just immutable static files served over standard HTTP Range requests.

### Packing Your Own Files

```bash
# Pull pre-built TXG v4 static HTTP-Range files directly from the official mirror (~17.9 GB full planet)
texspace pull planet --out data/txg_v4

# Or pack your own TXG v4 files from local SQLite shards:
# texspace pack-txg --from data/global --out data/txg_v4 --jobs 8
# texspace pack-tz-txg --from data/global/tz.db --out data/txg_v4/tz.txg

# Pack custom territory boundaries and private store catalogs
texspace pack-layer -i zones.geojson --name delivery_zones -o data/txg_v4/layers/delivery_zones.txg
texspace pack-overlay -i stores.csv --name stores -o data/txg_v4/overlays/stores.txg
```

### Required Bucket CORS & Cache Headers

Browsers need `Range` in `AllowedHeaders` and `Content-Range`, `Content-Length`, `Accept-Ranges` in `ExposeHeaders`:

```json
[
  {
    "AllowedOrigins": ["*"],
    "AllowedMethods": ["GET", "HEAD"],
    "AllowedHeaders": ["Range", "If-None-Match", "If-Modified-Since"],
    "ExposeHeaders": ["Content-Range", "Content-Length", "Accept-Ranges", "ETag"],
    "MaxAgeSeconds": 86400
  }
]
```

Upload all `.txg` files with `Content-Type: application/octet-stream` and `Cache-Control: public, max-age=31536000, immutable` (do not gzip-encode `.txg` files in transit — they are already block-compressed internally).

### Built-In Client Caching & Pre-Warming

By default (`cache: "auto"`), `Texspace.open()` caches downloaded byte ranges automatically using three layers:
1. **In-flight deduplication:** Concurrent queries requesting the same byte range share a single network fetch.
2. **In-memory LRU (24 MB):** Works everywhere, including Safari Private Mode and Node.js.
3. **Browser / Worker Cache API (`caches.open("texspace-txg-v4")`):** Survives page reloads so returning visitors skip cold boot entirely.

Call `geo.prefetch(lat, lon)` on page load (or `geo.warm(...)` during idle time) so the first user keystroke responds immediately:

```ts
await geo.prefetch(37.7749, -122.4194);

// Non-blocking background pre-warmer (yields to active user input, respects Save-Data)
geo.warm(["10 Downing Street, London, SW1A 2AA", { type: "timezone", lat: 37.7749, lon: -122.4194 }], {
  delayMs: 40,
});
```

---

## 2. Cloudflare Workers (Zero-Egress R2 Binding)

Bind your R2 bucket directly so range reads never leave Cloudflare's network ($0 egress):

```ts
import { Texspace, r2BucketTransport } from "texspace";
import wasmModule from "texspace/wasm/texspace_wasm_bg.wasm";

let cachedGeo: Promise<Texspace> | null = null;

function getGeo(env: Env) {
  if (!cachedGeo) {
    cachedGeo = Texspace.open("https://shards.texspace.dev/txg/v4", {
      wasm: wasmModule,
      transport: r2BucketTransport(env.TXG_BUCKET, "txg/v4"),
      cache: false,
    });
  }
  return cachedGeo;
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const geo = await getGeo(env);
    if (url.pathname === "/v1/search") {
      return Response.json(await geo.search(url.searchParams.get("text") || "", { limit: 5 }));
    }
    if (url.pathname === "/v1/enrich") {
      return Response.json(
        await geo.enrich(Number(url.searchParams.get("lat")), Number(url.searchParams.get("lon")), {
          reverse: true,
          timezone: true,
          layers: ["layers/us_states.txg", "layers/world_countries.txg"],
        })
      );
    }
    return new Response("Not Found", { status: 404 });
  },
};
```

See [`examples/cloudflare-worker/`](../../examples/cloudflare-worker/) for a complete Wrangler project.

---

## 3. Dedicated Self-Hosted Server (`texspace serve`)

### Hardware Sizing

| Coverage Scope | Min RAM | Disk (TXG v4) | Recommended Machine |
|---|---:|---:|---|
| Single state / metro (`us_ca`, `gb_lon`) | 256 MB | 0.1–0.4 GB | Any laptop or $4 VPS |
| Continent (`us` or `eu`) | 2 GB | 5.3–6.8 GB | 4 vCPU NVMe VPS |
| Full planet (128 shards + `router.txg` + `tz.txg` + layers) | 4 GB (16 GB rec.) | **17.9 GB** | 8 vCPU / 16 GB NVMe |

### Running with Docker or systemd

<!-- tabs -->
### Docker
```bash
docker run -d \
  --name texspace \
  -p 4000:4000 \
  -v texspace_data:/data \
  -e TEXSPACE_PULL_PRESET=us_ca \
  ghcr.io/nside/texspace:latest
```

### Linux systemd
```ini
[Unit]
Description=texspace Geocoding API
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/texspace serve --db /var/lib/texspace --host 127.0.0.1 --port 4000 --osm-sync minute
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
RestartSec=3
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
```
<!-- /tabs -->

### Zero-Downtime Upgrades

```bash
# Preview and apply incremental SHA-256 TXG v4 upgrades without re-downloading unchanged shards
texspace update --db /var/lib/texspace --check
texspace update --db /var/lib/texspace
systemctl restart texspace
```

*(If running legacy `--sqlite` shards, `texspace serve --osm-sync minute` also supports live OpenStreetMap diff hot-reloads via `systemctl reload texspace`.)*

---

## 4. Troubleshooting

| Symptom | Likely Cause | Fix |
|---|---|---|
| Browser `TypeError: Failed to fetch` on a custom bucket | Missing `Range` CORS header | Add `Range` to `AllowedHeaders` and `Content-Range` to `ExposeHeaders` in your bucket CORS settings. |
| `HTTP Range ... returned short body` | Static host ignores `Range:` or re-compresses `.txg` with gzip | Serve `.txg` as raw `application/octet-stream` with `Accept-Ranges: bytes` and no gzip `Content-Encoding`. |
| First browser query feels slow (300–500 ms) | Cold router + region boot | Call `geo.prefetch(lat, lon)` on page mount, or enable `geoip="auto"` on `<texspace-address-input>`. |
| `<texspace-address-input>` isn't autofilling sibling fields | Inputs outside `<form>` or missing tokens | Place inputs in the same `<form>` and add standard `autocomplete="address-level2"` or `data-texspace="city"`. |
