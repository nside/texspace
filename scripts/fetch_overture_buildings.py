#!/usr/bin/env python3
"""
Stream California + Hawaii Overture Maps Building Rooftop Centroids directly from public S3
(`s3://overturemaps-us-west-2/release/2026-11-18.0/theme=buildings/type=building/*.parquet`)
using DuckDB GeoParquet bbox predicate pushdown (zero AWS credentials required).

Filters out tiny sheds/garages (< 25 m²) and writes compact `lat\tlon\tarea_m2` TSV files
for `texspace build-buildings`:
  - data/subset/overture_hi_buildings.tsv
  - data/subset/overture_ca_buildings.tsv
"""

from __future__ import annotations

import argparse
import time
from pathlib import Path

import duckdb

RELEASE = "2026-11-18.0"
BLD_URI = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=buildings/type=building/*.parquet"

REGIONS = {
    "ca": (32.3, -124.8, 42.2, -113.9),
    "hi": (18.5, -161.0, 22.8, -154.5),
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


def export_buildings(con: duckdb.DuckDBPyConnection, reg_key: str, out_path: Path, min_area_m2: float) -> int:
    min_lat, min_lon, max_lat, max_lon = REGIONS[reg_key]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    print(f"[overture buildings:{reg_key}] querying S3 release {RELEASE} (area>={min_area_m2}m²) -> {out_path} ...", flush=True)
    # Approximate planar area in m² directly from bbox (fast pushdown, zero geometry reprojection overhead!)
    # and compute accurate rooftop centroid via ST_Centroid(geometry).
    sql = f"""
    COPY (
        WITH filtered AS (
            SELECT
                (bbox.ymin + bbox.ymax) * 0.5 AS mid_lat,
                (bbox.ymax - bbox.ymin) * 111132.0
                    * ((bbox.xmax - bbox.xmin) * 111319.0 * COS(RADIANS((bbox.ymin + bbox.ymax) * 0.5))) AS bbox_area_m2,
                ST_Centroid(geometry) AS ctr
            FROM read_parquet('{BLD_URI}', filename=false)
            WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
              AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
        )
        SELECT
            ROUND(ST_Y(ctr), 6) AS lat,
            ROUND(ST_X(ctr), 6) AS lon,
            ROUND(bbox_area_m2 * 0.72, 1) AS area_m2
        FROM filtered
        WHERE bbox_area_m2 * 0.72 >= {min_area_m2}
    ) TO '{out_path}' (HEADER, DELIMITER '\t', QUOTE '');
    """
    con.execute(sql)
    n = sum(1 for _ in open(out_path, "rb")) - 1
    print(
        f"[overture buildings:{reg_key}] wrote {n:,} rooftops in {time.perf_counter()-t0:.1f}s "
        f"({out_path.stat().st_size / (1024*1024):.1f} MB)",
        flush=True,
    )
    return n


def main() -> None:
    parser = argparse.ArgumentParser(description="Fetch Overture Maps CA+HI Building Rooftops via DuckDB")
    parser.add_argument("--regions", default="hi,ca", help="Comma-separated regions: hi,ca")
    parser.add_argument("--min-area-m2", type=float, default=25.0)
    args = parser.parse_args()

    con = setup_duckdb()
    for reg in [r.strip().lower() for r in args.regions.split(",") if r.strip()]:
        export_buildings(con, reg, Path(f"data/subset/overture_{reg}_buildings.tsv"), args.min_area_m2)


if __name__ == "__main__":
    main()
