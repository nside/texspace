#!/usr/bin/env python3
"""Pull high-signal multilingual landmarks & POIs with full `names.common` aliases from
Overture Maps (`theme=places`) in one global DuckDB pass, caching to
`data/global/staging/_global_overture_multilingual_landmarks.tsv` (~10–25 MB).

Fixes multilingual landmark coverage worldwide (e.g. `Taipei 101` <-> `台北101`,
`Tokyo Tower` <-> `東京タワー`, `Sky Tower`, `Eiffel Tower` <-> `에펠탑`, etc.) without
rebuilding all 127 shards from scratch (ingested via `texspace enrich-planet`).
"""

from __future__ import annotations

import os
import time
from pathlib import Path

import duckdb

STAGING = Path("data/global/staging")
OUT_TSV = STAGING / "_global_overture_multilingual_landmarks.tsv"
RELEASE = os.environ.get("OVERTURE_RELEASE", "2026-11-18.0")


def main() -> None:
    STAGING.mkdir(parents=True, exist_ok=True)
    if OUT_TSV.exists() and OUT_TSV.stat().st_size > 1_000_000:
        print(f"[overture:multilingual] using cached {OUT_TSV} ({OUT_TSV.stat().st_size/1e6:.1f} MB)")
        return

    t0 = time.perf_counter()
    con = duckdb.connect()
    con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("INSTALL httpfs; LOAD httpfs;")
    con.execute("SET s3_region='us-west-2';")
    con.execute("SET threads=16;")

    uri = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=places/type=place/*.parquet"
    tmp = OUT_TSV.with_suffix(".tmp.tsv")
    print(f"[overture:multilingual] querying {uri} ...", flush=True)
    con.execute(
        f"""
        COPY (
            SELECT
                id,
                REPLACE(REPLACE(TRIM(names.primary), CHR(9), ' '), CHR(10), ' ') AS name,
                COALESCE(taxonomy.primary, basic_category, '') AS category,
                ROUND(confidence, 3) AS confidence,
                ROUND(ST_Y(geometry), 6) AS lat,
                ROUND(ST_X(geometry), 6) AS lon,
                REPLACE(REPLACE(TRIM(
                    ARRAY_TO_STRING(
                        LIST_DISTINCT(
                            LIST_FILTER(
                                COALESCE(MAP_VALUES(names.common), []),
                                x -> x IS NOT NULL AND TRIM(x) != '' AND TRIM(x) != TRIM(names.primary)
                            )
                        ),
                        '|'
                    )
                ), CHR(9), ' '), CHR(10), ' ') AS alt_names
            FROM read_parquet('{uri}', filename=false)
            WHERE COALESCE(operating_status, 'open') = 'open'
              AND names.primary IS NOT NULL
              AND LENGTH(TRIM(names.primary)) >= 2
              AND LENGTH(TRIM(names.primary)) <= 80
              AND confidence >= 0.72
              AND (
                  (
                      names.common IS NOT NULL
                      AND LEN(MAP_VALUES(names.common)) >= 1
                      AND (
                          LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%landmark%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%historic%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%monument%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%museum%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%tower%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%bridge%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%cathedral%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%castle%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%palace%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%temple%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%shrine%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%mosque%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%stadium%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%airport%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%train_station%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%attraction%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%observation%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%opera%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%park%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%university%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%square%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%plaza%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%zoo%'
                          OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%aquarium%'
                      )
                  )
                  OR (
                      confidence >= 0.80
                      AND LOWER(COALESCE(taxonomy.primary, basic_category, '')) IN (
                          'landmark_and_historical_building', 'monument', 'historic_site',
                          'observation_deck', 'castle', 'palace', 'cathedral', 'airport',
                          'international_airport', 'stadium', 'opera_house', 'amusement_park'
                      )
                  )
              )
        ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
        """
    )
    tmp.replace(OUT_TSV)
    lines = sum(1 for _ in open(OUT_TSV, "rb")) - 1
    print(
        f"[overture:multilingual] wrote {lines:,} landmarks -> {OUT_TSV} "
        f"({OUT_TSV.stat().st_size/1e6:.1f} MB) in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )


if __name__ == "__main__":
    main()
