# Cloudflare R2 Per-Range Edge Worker (`shards.texspace.dev/txg/*`)

Eliminates Cloudflare R2 custom-domain whole-file cache-fill stalls (`1.2–15.6 s` on cold shards) and the `>512 MB` `HTTP 200` bypass bug (`br_se.txg` 807 MB / `br_other.txg` 547 MB) by:

1. Reading **only the requested byte range** directly from R2 (`env.SHARDS_BUCKET.get(key, { range })`).
2. Caching **each individual 16–64 KB byte slice** in Cloudflare's POP edge cache (`caches.default`), keyed by `${origin}${pathname}?__txg_r=${start}-${end}`.
3. Answering `OPTIONS` CORS preflights directly at the edge (`~15 ms`), while remaining 100% compatible with standard RFC 9110 `Range: bytes=start-end` (`206 Partial Content`) and optional CORS-simple `?r=start-end` (`200 OK`).

## Deploy

```bash
cd deploy/cf-shards-worker
npx wrangler login        # once (or export CLOUDFLARE_API_TOKEN=...)
npx wrangler deploy
```

## Verify Live

```bash
# 1. 807 MB shard must return HTTP 206 with 16,384 bytes (NOT HTTP 200 846 MB!)
curl -sS -D - -o /dev/null -H "Range: bytes=800000000-800016383" \
  https://shards.texspace.dev/txg/v3/shards/br_se.txg

# 2. Second identical request must return X-Txg-Cache: HIT in ~15-30 ms
curl -sS -D - -o /dev/null -H "Range: bytes=800000000-800016383" \
  https://shards.texspace.dev/txg/v3/shards/br_se.txg
```

## Local Unit Test

```bash
node deploy/cf-shards-worker/test.mjs
```
