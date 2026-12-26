# texspace-txg Cloudflare Worker (Serverless Planet Geocoder)

Deploy a planet-scale geocoding, verification, autocomplete, and reverse-geocoding API on Cloudflare Workers with **zero servers and zero databases**.

Every request runs pure-Rust WebAssembly (`texspace_wasm_bg.wasm`) against static `.txg` archives (`router.txg` + 128 `shards/*.txg`) over HTTP `206 Partial Content` Range requests (or direct R2 bindings).

The Worker imports the SDK and its compiled WASM module from `../../js`. Run it from this checkout. The SDK shares the compiled module while each request gets an independent client. The first archive read resolves the public CDN or R2 `txg/v4/manifest.json` and pins the request to the published `releases/<digest>/` prefix. Legacy manifests without a release still use the original paths.

## Test locally

Run `node --test test.mjs` in this directory with Node.js 22. The tests use the local WASM module, a synthetic empty router, and mocked HTTP and R2 reads.

## Quick Deploy

The default configuration uses the public CDN. To use your own R2 bucket, enable the `TXG_BUCKET` binding in `wrangler.toml`. For a custom HTTP origin, set `TXG_BASE_URL` to the complete static archive directory, including the release prefix when applicable.

```bash
npx wrangler deploy
```

## Example Calls

```bash
curl "https://<your-worker>.workers.dev/v1/search?text=10+Downing+Street,+London,+SW1A+2AA"
curl "https://<your-worker>.workers.dev/v1/verify?text=4865+Mission+St+Apt+4B+94112+Sacramento"
curl "https://<your-worker>.workers.dev/v1/autocomplete?text=4865+Miss&focus.point.lat=37.72&focus.point.lon=-122.44"
curl "https://<your-worker>.workers.dev/v1/reverse?point.lat=37.7485&point.lon=-122.5020"
```
