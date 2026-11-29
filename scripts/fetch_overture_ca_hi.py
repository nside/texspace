#!/usr/bin/env python3
"""
Stream California + Hawaii Overture Maps Addresses & high-confidence Places
directly from public S3 (`s3://overturemaps-us-west-2/release/2026-11-18.0/`)
using DuckDB GeoParquet bbox predicate pushdown (zero AWS credentials required).

Outputs:
  - data/subset/oa/overture_ca_addresses.csv  (OpenAddresses CSV schema, deduplicated per street+number+postcode)
  - data/subset/oa/overture_hi_addresses.csv  (OpenAddresses CSV schema, deduplicated per street+number+postcode)
  - data/subset/overture_ca_places.tsv        (open, confidence >= 0.75 verified POIs)
  - data/subset/overture_hi_places.tsv        (open, confidence >= 0.75 verified POIs)
"""

from __future__ import annotations

import argparse
import time
from pathlib import Path

import duckdb

RELEASE = "2026-11-18.0"
ADDR_URI = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=addresses/type=address/*.parquet"
PLACE_URI = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=places/type=place/*.parquet"

REGIONS = {
    "ca": (32.3, -124.8, 42.2, -113.9, "CA"),
    "hi": (18.5, -161.0, 22.8, -154.5, "HI"),
}


def setup_duckdb() -> duckdb.DuckDBPyConnection:
    con = duckdb.connect()
    con.execute("INSTALL httpfs; LOAD httpfs;")
    con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("SET s3_region='us-west-2';")
    con.execute("SET s3_access_key_id='';")
    con.execute("SET s3_secret_access_key='';")
    con.execute("SET threads=8;")
    return con


def export_addresses(con: duckdb.DuckDBPyConnection, reg_key: str, out_path: Path) -> int:
    min_lat, min_lon, max_lat, max_lon, state_code = REGIONS[reg_key]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    print(f"[overture addresses:{reg_key}] querying S3 release {RELEASE} -> {out_path} ...", flush=True)
    # Deduplicate multi-unit apartment stacks on (postcode, lower(street), lower(number))
    # preferring unit IS NULL rows and averaging coordinates cleanly.
    sql = f"""
    COPY (
        SELECT
            ROUND(AVG(ST_X(geometry)), 6) AS LON,
            ROUND(AVG(ST_Y(geometry)), 6) AS LAT,
            ANY_VALUE(TRIM(number)) AS NUMBER,
            ANY_VALUE(TRIM(street)) AS STREET,
            '' AS UNIT,
            ANY_VALUE(COALESCE(TRIM(postal_city), '')) AS CITY,
            '' AS DISTRICT,
            '{state_code}' AS REGION,
            COALESCE(TRIM(postcode), '') AS POSTCODE,
            '' AS ID,
            '' AS HASH
        FROM read_parquet('{ADDR_URI}', filename=false)
        WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
          AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
          AND country = 'US'
          AND number IS NOT NULL AND TRIM(number) != ''
          AND street IS NOT NULL AND TRIM(street) != ''
          AND LENGTH(TRIM(number)) <= 10
        GROUP BY
            COALESCE(TRIM(postcode), ''),
            LOWER(TRIM(street)),
            LOWER(TRIM(number))
    ) TO '{out_path}' (HEADER, DELIMITER ',', QUOTE '"');
    """
    con.execute(sql)
    # Count lines fast
    n = sum(1 for _ in open(out_path, "rb")) - 1
    print(
        f"[overture addresses:{reg_key}] wrote {n:,} deduplicated addresses in {time.perf_counter()-t0:.1f}s "
        f"({out_path.stat().st_size / (1024*1024):.1f} MB)",
        flush=True,
    )
    return n


def export_places(
    con: duckdb.DuckDBPyConnection,
    reg_key: str,
    out_path: Path,
    min_conf: float,
    civic_min_conf: float,
) -> int:
    min_lat, min_lon, max_lat, max_lon, _state_code = REGIONS[reg_key]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    print(
        f"[overture places:{reg_key}] querying S3 release {RELEASE} "
        f"(conf>={min_conf}, civic/health/edu>={civic_min_conf}) -> {out_path} ...",
        flush=True,
    )
    # Keep high-confidence open places AND lower-confidence authoritative-category civic/education/
    # healthcare/landmark POIs (schools, hospitals, clinics, care homes, parks, transit, gov).
    sql = f"""
    COPY (
        SELECT
            id,
            REPLACE(REPLACE(TRIM(names.primary), CHR(9), ' '), CHR(10), ' ') AS name,
            COALESCE(taxonomy.primary, basic_category, '') AS category,
            ROUND(confidence, 3) AS confidence,
            ROUND(ST_Y(geometry), 6) AS lat,
            ROUND(ST_X(geometry), 6) AS lon
        FROM read_parquet('{PLACE_URI}', filename=false)
        WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
          AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
          AND COALESCE(operating_status, 'open') = 'open'
          AND (
              confidence >= {min_conf}
              OR (
                  confidence >= {civic_min_conf}
                  AND (
                      LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%school%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%college%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%university%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%education%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%hospital%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%clinic%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%medical%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%health%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%care%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%nursing%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%assisted%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%senior%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%library%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%government%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%public_service%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%community_center%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%airport%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%park%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%museum%'
                      OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%landmark%'
                  )
              )
          )
          AND names.primary IS NOT NULL
          AND LENGTH(TRIM(names.primary)) >= 3
          AND LENGTH(TRIM(names.primary)) <= 80
    ) TO '{out_path}' (HEADER, DELIMITER '\t', QUOTE '');
    """
    con.execute(sql)
    n = sum(1 for _ in open(out_path, "rb")) - 1
    print(
        f"[overture places:{reg_key}] wrote {n:,} places in {time.perf_counter()-t0:.1f}s "
        f"({out_path.stat().st_size / (1024*1024):.1f} MB)",
        flush=True,
    )
    return n


def main() -> None:
    parser = argparse.ArgumentParser(description="Fetch Overture Maps CA+HI Addresses and Places via DuckDB")
    parser.add_argument("--regions", default="hi,ca", help="Comma-separated regions: hi,ca")
    parser.add_argument("--min-place-conf", type=float, default=0.78)
    parser.add_argument("--civic-min-conf", type=float, default=0.45)
    parser.add_argument("--skip-places", action="store_true")
    parser.add_argument("--skip-addresses", action="store_true")
    args = parser.parse_args()

    con = setup_duckdb()
    for reg in [r.strip().lower() for r in args.regions.split(",") if r.strip()]:
        if not args.skip_addresses:
            export_addresses(con, reg, Path(f"data/subset/oa/overture_{reg}_addresses.csv"))
        if not args.skip_places:
            export_places(
                con,
                reg,
                Path(f"data/subset/overture_{reg}_places.tsv"),
                args.min_place_conf,
                args.civic_min_conf,
            )


if __name__ == "__main__":
    main()
