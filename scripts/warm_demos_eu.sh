#!/usr/bin/env bash
# Keep Cloudflare EU edge PoP (HEL) + Upper Tier + local Hetzner API SQLite page cache warm
# for EVERY serverless TXG v2 demo, prototype (/checkout, /locator, /enrich, /batch, /agents, /offline, /docs),
# and hosted API workbench route.
# Runs via systemd timer (`texspace-warm-demos.timer`) every 15 minutes on Hetzner.

set -euo pipefail

BIN="${TEXSPACE_BIN:-/usr/local/bin/texspace}"
TXG_URL="${TXG_URL:-https://shards.texspace.dev/txg/v3}"
API_URL="${API_URL:-http://127.0.0.1:4000}"
SITE_URL="${SITE_URL:-https://texspace.dev}"

log() { echo "[$(date -u +'%Y-%m-%dT%H:%M:%SZ')] $*"; }

log "Warming TXG v3 demo examples against ${TXG_URL}..."

SEARCH_QUERIES=(
  "10 Downing Street, London, SW1A 2AA"
  "10 Downing Street, London"
  "4865 Mission St Apt 4B, San Francisco, CA 94112"
  "4865 Mission St, San Francisco, CA 94112"
  "4865 Mission St Apt 4B 94112 Oakland"
  "2750 Middlefield Rd, Palo Alto, CA 94306"
  "2750 Middlefield Rd, Palo Alto, CA"
  "4865 Mision St, San Francisco, CA 94112"
  "10 Dwoning Street, London"
  "California"
  "France"
  "Paris"
  "London"
  "New York"
  "Berlin"
  "Tokyo"
  "Chicago"
  "YUL"
  "H3B 2Y5"
  "1735 Market St, Philadelphia, PA 19103"
  "11350 W Civic Center Dr, Avondale, AZ 85323"
  "1012 JS"
  "Avenida Paulista 1578, São Paulo 01310-200"
  "Friedrichstraße 43, Berlin"
  "150-0001"
  "YQB"
  "SFO"
  "Montreal"
)

for q in "${SEARCH_QUERIES[@]}"; do
  "$BIN" txg --txg "$TXG_URL" --mode search --limit 3 "$q" >/dev/null 2>&1 || log "WARN: search failed for: $q"
done

VERIFY_QUERIES=(
  "4865 Mission St Apt 4B, San Francisco, CA 94112"
  "4865 Mission St Apt 4B 94112 Oakland"
  "10 Downing Street, London, SW1A 2AA"
  "2750 Middlefield Rd, Palo Alto, CA 94306"
  "H3B 2Y5"
)
for q in "${VERIFY_QUERIES[@]}"; do
  "$BIN" txg --txg "$TXG_URL" --mode verify "$q" >/dev/null 2>&1 || log "WARN: verify failed for: $q"
done

for q in "2750 Mid" "4865 Miss"; do
  "$BIN" txg --txg "$TXG_URL" --mode autocomplete --limit 4 "$q" >/dev/null 2>&1 || log "WARN: autocomplete failed for: $q"
done

NEARBY_QUERIES=(
  "stations within 2km of 10 Downing Street, London"
  "warehouses within 2km of 4865 Mission St, San Francisco, CA 94112"
  "chargers within 3km of 2750 Middlefield Rd, Palo Alto, CA"
)
for q in "${NEARBY_QUERIES[@]}"; do
  "$BIN" txg --txg "$TXG_URL" --mode nearby --radius 3000 --limit 10 "$q" >/dev/null 2>&1 || log "WARN: nearby failed for: $q"
done

REVERSE_COORDS=(
  "37.7485 -122.5020"
  "37.7717 -122.4167"
  "37.7750 -122.4190"
)
for pair in "${REVERSE_COORDS[@]}"; do
  read -r lat lon <<< "$pair"
  "$BIN" txg --txg "$TXG_URL" --mode reverse --lat "$lat" --lon "$lon" --limit 1 >/dev/null 2>&1 || log "WARN: reverse failed for: $lat,$lon"
done

ENRICH_COORDS=(
  "37.43296 -122.12910"
  "37.6190 -122.3750"
  "37.72047 -122.43765"
  "40.7484 -73.9857"
  "51.50334 -0.12740"
  "35.6762 139.6503"
)
for pair in "${ENRICH_COORDS[@]}"; do
  read -r lat lon <<< "$pair"
  "$BIN" txg --txg "$TXG_URL" --mode enrich --lat "$lat" --lon "$lon" --geometry \
    --layers layers/us_states.txg --layers layers/world_countries.txg >/dev/null 2>&1 \
    || log "WARN: enrich failed for: $lat,$lon"
done

TZ_COORDS=(
  "37.7749 -122.4194"
  "51.5034 -0.1276"
  "48.8566 2.3522"
  "45.5017 -73.5673"
  "52.5200 13.4050"
  "35.6762 139.6503"
  "-23.5614 -46.6559"
)
for pair in "${TZ_COORDS[@]}"; do
  read -r lat lon <<< "$pair"
  "$BIN" txg --txg "$TXG_URL" --mode timezone --lat "$lat" --lon "$lon" >/dev/null 2>&1 || log "WARN: timezone failed for: $lat,$lon"
done

log "Warming static catalogs & WASM assets..."
for url in \
  "https://shards.texspace.dev/mobile/latest.json" \
  "${SITE_URL}/wasm/texspace_wasm_bg.wasm?v=27" \
  "${SITE_URL}/wasm/texspace_wasm.js?v=27" \
  "${SITE_URL}/wasm/sf_city.txw.zst"; do
  curl -fsS --max-time 15 -H "Accept-Encoding: br, gzip" "$url" >/dev/null || log "WARN: asset warm failed for: $url"
done

log "Warming local API SQLite page cache against ${API_URL}..."
API_PATHS=(
  "/health"
  "/v1/search?text=10+Downing+Street,+London&format=compact&size=2"
  "/v1/search?text=4865+Mission+St+Apt+4B,+San+Francisco,+CA+94112&format=compact&size=2"
  "/v1/search?text=California&format=compact&size=2"
  "/v1/search?text=France&format=compact&size=2"
  "/v1/search?text=10+Dwoning+Street,+Lnodon&size=3&format=compact"
  "/v1/search?text=10+Dwoning+Street,+Lnodon&size=3"
  "/v1/verify?text=1735+Market+Street,+52nd+Floor+Philadelphia+PA+19103"
  "/v1/verify?text=4865+Mission+St+94112+Oakland"
  "/v1/verify?text=4865+Mission+St+Apt+4B+94112+Oakland"
  "/v1/search?text=4865+Mission+St+Apt+4B+94112+Oakland&size=3"
  "/v1/verify?text=Marienplatz+8,+80331+M%C3%BCnchen"
  "/v1/nearby?q=hospitals+within+4km+of+SFO&size=3&format=compact"
  "/v1/nearby?q=hospitals+within+4km+of+SFO&size=3"
  "/v1/reverse?point.lat=51.5034&point.lon=-0.1276&format=compact&size=2"
  "/v1/reverse?point.lat=37.72047&point.lon=-122.43765&format=compact&size=2"
  "/v1/reverse?point.lat=48.8566&point.lon=2.3522&format=compact&size=2"
  "/v1/geoip?ip=8.8.8.8"
  "/v1/geoip?ip=1.1.1.1"
  "/v1/timezone?location=37.7749,-122.4194"
  "/v1/timezone?location=27.7172,85.3240"
  "/v1/timezone?location=-33.8688,151.2093"
)
for p in "${API_PATHS[@]}"; do
  curl -fsS --max-time 15 "${API_URL}${p}" >/dev/null || log "WARN: api warm failed for: $p"
done

log "Done warming all TXG v3 + API demo examples."
