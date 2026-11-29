#!/usr/bin/env bash
set -euo pipefail

# Reproducible Phase 0 data fetcher for California + Hawaii Pelias subset.
# Downloads raw sources into data/raw/, decompresses WOF SQLite DBs, and extracts
# compact California + Hawaii SQLite/TSV/CSV files into data/subset/.

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
RAW_DIR="$ROOT_DIR/data/raw"
SUBSET_DIR="$ROOT_DIR/data/subset"

mkdir -p "$RAW_DIR/oa" "$SUBSET_DIR/oa"

echo "=== 1. Downloading raw sources ==="
curl -Z -fSL \
  -o "$RAW_DIR/hawaii-latest.osm.pbf" \
    "https://download.geofabrik.de/north-america/us/hawaii-latest.osm.pbf" \
  -o "$RAW_DIR/california-latest.osm.pbf" \
    "https://download.geofabrik.de/north-america/us/california-latest.osm.pbf" \
  -o "$RAW_DIR/whosonfirst-data-admin-us-latest.db.bz2" \
    "https://data.geocode.earth/wof/dist/sqlite/whosonfirst-data-admin-us-latest.db.bz2" \
  -o "$RAW_DIR/whosonfirst-data-postalcode-us-latest.db.bz2" \
    "https://data.geocode.earth/wof/dist/sqlite/whosonfirst-data-postalcode-us-latest.db.bz2" \
  -o "$RAW_DIR/US.zip" \
    "https://download.geonames.org/export/dump/US.zip" \
  -o "$RAW_DIR/oa/sf_eas.csv" \
    "https://data.sf.gov/api/views/3mea-di5p/rows.csv?accessType=DOWNLOAD"

echo "=== 2. Decompressing WOF SQLite archives ==="
for bz in "$RAW_DIR"/whosonfirst-*.db.bz2; do
  db="${bz%.bz2}"
  if [[ ! -f "$db" ]]; then
    bzip2 -dk "$bz"
  fi
done

echo "=== 3. Linking OSM extracts ==="
ln -sf "../raw/hawaii-latest.osm.pbf" "$SUBSET_DIR/hawaii.osm.pbf"
ln -sf "../raw/california-latest.osm.pbf" "$SUBSET_DIR/california.osm.pbf"

echo "=== 4. Extracting WOF + GeoNames + Address subsets ==="
python3 "$ROOT_DIR/scripts/extract_subset.py" --raw-dir "$RAW_DIR" --out-dir "$SUBSET_DIR"

echo "Done! Subset files are in $SUBSET_DIR"
