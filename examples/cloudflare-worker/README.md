# texspace-txg Cloudflare Worker (Serverless Planet Geocoder)

Deploy a planet-scale geocoding, verification, autocomplete, and reverse-geocoding API on Cloudflare Workers with **zero servers and zero databases**.

Every request runs pure-Rust WebAssembly (`texspace_wasm_bg.wasm`) against static `.txg` archives (`router.txg` + 128 `shards/*.txg`) over HTTP `206 Partial Content` Range requests (or direct R2 bindings).

## Quick Deploy

```bash
# Copy the built WASM package alongside worker.js
cp -r ../../site/wasm ./wasm

# Deploy to Cloudflare Workers
npx wrangler deploy
```

## Example Calls

```bash
curl "https://<your-worker>.workers.dev/v1/search?text=10+Downing+Street,+London,+SW1A+2AA"
curl "https://<your-worker>.workers.dev/v1/verify?text=4865+Mission+St+Apt+4B+94112+Oakland"
curl "https://<your-worker>.workers.dev/v1/autocomplete?text=4865+Miss&focus.point.lat=37.72&focus.point.lon=-122.44"
curl "https://<your-worker>.workers.dev/v1/reverse?point.lat=37.7485&point.lon=-122.5020"
```
