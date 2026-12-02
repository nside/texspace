# Deployment, Caching & Self-Hosting Guide

`texspace` runs in three production topologies — mix and match them freely:

| Topology | Infrastructure | Latency | Monthly Cost | Best For |
|---|---|---|---:|---|
| **1. Static CDN (`TXG` v2 + WASM)** | R2 / S3 / GCS / GitHub Pages | `40–150 ms` warm | **~$0–$2/mo** | Checkout forms, MapLibre maps, client-side batch CSV, privacy-first apps |
| **2. Edge Worker (Cloudflare Workers + R2)** | Worker + R2 binding | `15–60 ms` | **~$5/mo** | Zero-egress serverless REST API at the edge |
| **3. Self-Hosted Server (`texspace serve`)** | Single NVMe VPS (4–16 GB RAM) | **`1–24 ms` p50** | **~$10–$35/mo** | High-volume `/v1/batch`, offline GeoIP, MCP agents, private VPCs |

---

## 1. Self-Hosting Static `.txg` Archives (R2 / S3 / GCS / Caddy)

### Packing Your Own Shards, Layers & Overlays

```bash
# Pack SQLite shards (`data/global`) into HTTP-Range `.txg` archives (`router.txg` + `shards/*.txg`)
texspace pack-txg --from data/global --out data/txg_v2 --jobs 8

# Pack offline timezone DB into static `tz.txg`
texspace pack-tz-txg --from data/global/tz.db --out data/txg_v2/tz.txg

# Pack custom polygon layers (`TXGL`) and private site overlays (`TXGO`)
texspace pack-layer -i zones.geojson --name delivery_zones -o data/txg_v2/layers/delivery_zones.txg
texspace pack-overlay -i stores.csv --name stores -o data/txg_v2/overlays/stores.txg
```

### CORS and Range Headers for R2 / S3 / CDN

Browsers require `Range` in `AllowedHeaders` and `Content-Range`, `Content-Length`, `Accept-Ranges` in `ExposeHeaders` so `fetch()` can issue HTTP `206 Partial Content` reads:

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

Upload all `.txg` files with `Content-Type: application/octet-stream` and `Cache-Control: public, max-age=31536000, immutable`. Because TXG block offsets are deterministic and immutable per release, Cloudflare/CloudFront edge caches achieve >95% cache hit ratios on popular blocks.

### Caddy Reverse Proxy Snippet (Optional Custom Domain)

```caddyfile
geo.example.com {
    handle /txg/* {
        header Access-Control-Allow-Origin "*"
        header Access-Control-Allow-Methods "GET, HEAD, OPTIONS"
        header Access-Control-Allow-Headers "Range, If-None-Match, If-Modified-Since"
        header Access-Control-Expose-Headers "Content-Length, Content-Range, Accept-Ranges, ETag"
        reverse_proxy https://your-r2-public-domain.r2.dev {
            header_up Host your-r2-public-domain.r2.dev
        }
    }
}
```

### Client Caching Behavior

`Texspace.open()` wraps `httpRangeTransport` in `cachedRangeTransport` by default (`cache: "auto"`):
1. **In-flight request coalescing:** Concurrent queries or `warm()` calls requesting the same byte range share a single HTTP 206 fetch.
2. **In-memory LRU:** 512 entries / 24 MB cap (works even in Safari Private Mode, non-HTTPS localhost, and Node.js).
3. **Persistent Cache API (`caches.open("texspace-txg-v2")`):** Survives page reloads in browsers and Cloudflare Workers, giving returning users 0-RTT `router.txg` boot. Pass `{ cache: false }` to disable or `{ cache: "my-custom-ns" }` to isolate namespaces.

---

## 2. Cloudflare Workers (Zero-Egress R2 Binding)

Bind your R2 bucket directly in `wrangler.toml` so range reads never leave Cloudflare's network ($0 egress):

```toml
name = "texspace-edge"
main = "worker.js"
compatibility_date = "2025-01-01"

[[r2_buckets]]
binding = "TXG_BUCKET"
bucket_name = "texspace-shards"
```

```ts
import { Texspace, r2BucketTransport } from "texspace";
import wasmModule from "texspace/wasm/texspace_wasm_bg.wasm";

let cachedGeo: Promise<Texspace> | null = null;

function getGeo(env: Env) {
  if (!cachedGeo) {
    cachedGeo = Texspace.open("https://shards.texspace.dev/txg/v2", {
      wasm: wasmModule,
      transport: r2BucketTransport(env.TXG_BUCKET, "txg/v2"),
      cache: false, // R2 binding is already local; WASM TxgCache handles hot blocks in-isolate
    });
  }
  return cachedGeo;
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const geo = await getGeo(env);

    if (url.pathname === "/v1/search") {
      const q = url.searchParams.get("text") || "";
      return Response.json(await geo.search(q, { limit: 5 }));
    }
    if (url.pathname === "/v1/enrich") {
      const lat = Number(url.searchParams.get("lat"));
      const lon = Number(url.searchParams.get("lon"));
      return Response.json(
        await geo.enrich(lat, lon, {
          reverse: true,
          timezone: true,
          spatial: true,
          layers: ["layers/us_states.txg", "layers/world_countries.txg"],
        })
      );
    }
    return new Response("Not Found", { status: 404 });
  },
};
```

See [`examples/cloudflare-worker/`](../../examples/cloudflare-worker/) for a complete deployable project.

---

## 3. Self-Hosted Local API Server (`texspace serve`)

### Hardware Sizing

| Deployment Scope | Min RAM | Disk (raw / zstd) | Typical Box |
|---|---:|---:|---|
| Single state/metro (`us_ca`, `gb_lon`) | 256 MB | 0.2–1.0 GB | Any laptop or $4 VPS |
| Continent (`us` or `eu`) | 2 GB | 25–35 GB | 4 vCPU NVMe VPS |
| Full Planet (core + router, 128 shards) | 4 GB (16 GB rec.) | 66.5 GB / 23.1 GB | 8 vCPU / 16 GB NVMe |
| Full Planet (`--with-all`: +3.54B buildings, 20.9M parcels, GeoIP, TZ) | 4 GB (16 GB rec.) | 291 GB / 86.4 GB | 8 vCPU / 16–32 GB NVMe |

Heap usage stays around ~65 MB idle — SQLite `mmap` lets the Linux OS page cache serve hot B-tree pages across threads automatically.

### Pulling Data & Running with systemd

```bash
# Pull desired preset (`us_ca`, `us`, `eu`, `apac`, `americas`, `planet`)
texspace pull planet --with-all --out /var/lib/texspace

# Verify index integrity
texspace audit --db /var/lib/texspace --check
```

`/etc/systemd/system/texspace.service`:

```ini
[Unit]
Description=texspace Geocoding API
After=network-online.target

[Service]
Type=simple
ExecStart=/usr/local/bin/texspace serve \
  --db /var/lib/texspace \
  --host 127.0.0.1 \
  --port 4000 \
  --osm-sync minute
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
RestartSec=3
LimitNOFILE=65535

[Install]
WantedBy=multi-user.target
```

### Zero-Downtime Monthly Upgrades & Live OSM Replication

- **Monthly planet updates (`texspace update`):** Diffs local SHA-256 digests recorded in `<db>/.texspace-manifest.json` against the latest release, downloads only changed shards/sidecars, atomically swaps files, and triggers zero-downtime hot reload via file-watch or `kill -HUP`:

  ```bash
  texspace update --db /var/lib/texspace --check
  texspace update --db /var/lib/texspace --prune-delta
  systemctl reload texspace
  ```

- **Minute-by-minute OpenStreetMap diffs (`--osm-sync minute`):** Streams official OSM `.osc.gz` diffs into `<db>/osm_delta.db` (including `<delete>` tombstones against immutable base shards) and hot-swaps readers with zero dropped requests.

### Docker Deployment

```bash
docker run -d \
  --name texspace \
  -p 4000:4000 \
  -v texspace_data:/data \
  -e TEXSPACE_PULL_PRESET=us_ca \
  ghcr.io/nside/texspace:latest
```

---

## 4. Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| Browser `TypeError: Failed to fetch` on custom bucket | Missing `Range` CORS header | Add `Range` to `AllowedHeaders` and `Content-Range` to `ExposeHeaders` in bucket CORS rules. |
| `HTTP Range ... returned short body` | Static host ignores `Range:` or applies gzip transfer compression to `.txg` | Ensure server supports HTTP `206 Partial Content` and serves `.txg` uncompressed (`Content-Type: application/octet-stream`, no `Content-Encoding: gzip`). |
| Node.js `fetch` fails on local `.txg` directory | `httpRangeTransport` expects `http(s)://` | Serve locally with any static Range server or pass a custom `transport` backed by `fs.promises.open` + `fileHandle.read`. |
| First browser query takes 300–500 ms | Cold `router.txg` + shard root fetch | Call `geo.prefetch(lat, lon)` on page load (or enable `geoip="auto"` on `<texspace-address-input>`). |
| `<texspace-address-input>` not auto-filling fields | Fields outside `<form>` or non-standard names | Place controls inside the same `<form>` and add standard `autocomplete="address-level2"` or `data-texspace="city"` attributes. |
