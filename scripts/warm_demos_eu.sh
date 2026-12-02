#!/usr/bin/env bash
# Keep Cloudflare EU edge PoP (HEL) + Upper Tier + local Hetzner API SQLite page cache warm
# for all serverless TXG v2 demo examples & hosted API workbench tabs.
# Runs via systemd timer (`texspace-warm-demos.timer`) on Hetzner.

set -euo pipefail

BIN="${TEXSPACE_BIN:-/usr/local/bin/texspace}"
TXG_URL="${TXG_URL:-https://shards.texspace.dev/txg/v2}"
API_URL="${API_URL:-http://127.0.0.1:4000}"

log() { echo "[$(date -u +'%Y-%m-%dT%H:%M:%SZ')] $*"; }

log "Warming TXG v2 demo examples against ${TXG_URL}..."

SEARCH_QUERIES=(
  "10 Downing Street, London, SW1A 2AA"
  "4865 Mission St Apt 4B, San Francisco, CA 94112"
  "4865 Mission St Apt 4B 94112 Oakland"
  "California"
  "France"
  "YUL"
  "H3B 2Y5"
  "2750 Middlefield Rd, Palo Alto, CA 94306"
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
  "$BIN" txg --txg "$TXG_URL" --mode search --limit 3 "$q" >/dev/null || log "WARN: search failed for: $q"
done

REVERSE_COORDS=(
  "37.7485 -122.5020"
  "37.7717 -122.4167"
  "37.7750 -122.4190"
)
for pair in "${REVERSE_COORDS[@]}"; do
  read -r lat lon <<< "$pair"
  "$BIN" txg --txg "$TXG_URL" --mode reverse --lat "$lat" --lon "$lon" --limit 1 >/dev/null || log "WARN: reverse failed for: $lat,$lon"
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
  "$BIN" txg --txg "$TXG_URL" --mode timezone --lat "$lat" --lon "$lon" >/dev/null || log "WARN: timezone failed for: $lat,$lon"
done

log "Warming local API SQLite page cache against ${API_URL}..."
API_PATHS=(
  "/health"
  "/v1/search?text=10+Downing+Street,+London&format=compact&size=2"
  "/v1/search?text=4865+Mission+St+Apt+4B,+San+Francisco,+CA+94112&format=compact&size=2"
  "/v1/search?text=California&format=compact&size=2"
  "/v1/verify?text=1735+Market+Street,+52nd+Floor+Philadelphia+PA+19103"
  "/v1/verify?text=4865+Mission+St+94112+Oakland"
  "/v1/reverse?point.lat=51.5034&point.lon=-0.1276&format=compact&size=2"
  "/v1/geoip?ip=8.8.8.8"
  "/v1/timezone?location=37.7749,-122.4194"
)
for p in "${API_PATHS[@]}"; do
  curl -fsS --max-time 10 "${API_URL}${p}" >/dev/null || log "WARN: api warm failed for: $p"
done

log "Done warming all TXG v2 + API demo examples."
