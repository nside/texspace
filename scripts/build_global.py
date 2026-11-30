#!/usr/bin/env python3
"""
High-speed local & cloud resumable global index builder for texspace.

Streams Overture Maps GeoParquet (`divisions`, `division_area`, `transportation/segment`,
`addresses`, `places`, and optional `buildings`) straight from public S3 via DuckDB
bbox/country predicate pushdown (zero AWS credentials), caches ALL staged extracts under
`<out>/staging/<shard_id>/` (never deletes staged files unless `--clean-temp` is explicitly
passed!), builds per-shard SQLite `core.db` (and optional `buildings.db` / `parcels.db`),
and assembles a planet-scale `router.db` v3 (RoaringBitmap + top_shards prominence +
embedded Global Admin Trigram index).

Scopes (from `config/global_shards.json`):
  --scope pilot   : US (CA, HI, NY, TX) + UK (London) + DE (Berlin) + FR (Paris) + JP (Tokyo) + CA (Ontario) + AU (NSW) [10 shards]
  --scope us      : All 50 US states + DC + PR [52 shards]
  --scope tier1   : All 52 US shards + 46 Tier-1 International shards [98 shards]
  --scope planet  : Full planet [116 balanced shards covering 100% of inhabited Earth]
  --shards id1,id2: Build any explicit subset of shard IDs

Examples:
  python3 scripts/build_global.py --scope pilot --out data/global --workers 4
  python3 scripts/build_global.py --scope us --out data/global --workers 4
  python3 scripts/build_global.py --scope planet --out data/global --workers 6 --with-buildings
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"


def make_duckdb(threads: int = 4) -> duckdb.DuckDBPyConnection:
    con = duckdb.connect()
    con.execute("INSTALL httpfs; LOAD httpfs;")
    con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("SET s3_region='us-west-2';")
    con.execute("SET s3_access_key_id='';")
    con.execute("SET s3_secret_access_key='';")
    con.execute(f"SET threads={threads};")
    con.execute("SET http_retries=5;")
    con.execute("SET http_retry_wait_ms=400;")
    return con


def shard_matches_scope(shard: dict, scope: str) -> bool:
    if "scopes" in shard:
        return scope in shard["scopes"]
    tier = shard.get("tier", "planet")
    if scope == "pilot":
        return tier == "pilot"
    if scope == "us":
        return tier == "us" or shard.get("country") in ("US", "PR")
    if scope == "tier1":
        return tier in ("pilot", "us", "tier1")
    if scope == "planet":
        return True
    return False


def stage_global_divisions_once(release: str, staging_root: Path, force: bool = False) -> Path:
    """Download & join Overture `division` + `division_area` ONCE globally into a cached local
    Parquet (~450 MB, ~25-40s on gigabit internet) so every shard slices its admin polygons
    locally from NVMe in ~0.1s with zero repeated S3 scans!"""
    out_parquet = staging_root / f"_global_divisions_{release}.parquet"
    if out_parquet.exists() and out_parquet.stat().st_size > 1_000_000 and not force:
        print(
            f"[divisions:global] using cached {out_parquet} "
            f"({out_parquet.stat().st_size / (1024*1024):.1f} MB)",
            flush=True,
        )
        return out_parquet

    staging_root.mkdir(parents=True, exist_ok=True)
    tmp_parquet = out_parquet.with_suffix(".tmp.parquet")
    t0 = time.perf_counter()
    div_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=divisions/type=division/*.parquet"
    area_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=divisions/type=division_area/*.parquet"
    print(f"[divisions:global] caching global Overture {release} divisions + simplified polygons -> {out_parquet} ...", flush=True)

    con = make_duckdb(threads=12)
    sql = f"""
    COPY (
        WITH areas AS (
            SELECT
                division_id,
                geometry,
                ROW_NUMBER() OVER (PARTITION BY division_id ORDER BY COALESCE(is_land, false) DESC, ST_Area(geometry) DESC) AS rn
            FROM read_parquet('{area_uri}', filename=false)
            WHERE subtype IN ('country', 'region', 'dependency', 'county', 'locality', 'localadmin', 'macrohood', 'neighborhood', 'microhood')
        )
        SELECT
            d.id,
            d.subtype,
            REPLACE(REPLACE(TRIM(d.names.primary), CHR(9), ' '), CHR(10), ' ') AS name,
            REPLACE(REPLACE(TRIM(
                ARRAY_TO_STRING(
                    LIST_FILTER(
                        [
                            COALESCE(d.names.common['en'], ''),
                            COALESCE(d.names.common['de'], ''),
                            COALESCE(d.names.common['fr'], ''),
                            COALESCE(d.names.common['es'], ''),
                            COALESCE(d.names.common['ja'], '')
                        ],
                        x -> x != '' AND x != d.names.primary
                    ),
                    '|'
                )
            ), CHR(9), ' '), CHR(10), ' ') AS alt_names,
            COALESCE(
                CASE
                    WHEN d.subtype = 'country' THEN d.country
                    WHEN d.subtype = 'region' AND d.region IS NOT NULL AND CONTAINS(d.region, '-') THEN SPLIT_PART(d.region, '-', 2)
                    ELSE ''
                END,
                ''
            ) AS shortcode,
            COALESCE(d.country, '') AS country,
            COALESCE(d.region, '') AS region,
            COALESCE(d.population, 0) AS population,
            ROUND(ST_Y(d.geometry), 6) AS lat,
            ROUND(ST_X(d.geometry), 6) AS lon,
            CASE
                WHEN a.geometry IS NULL THEN ''
                WHEN d.subtype IN ('country', 'region', 'dependency') THEN ST_AsText(ST_SimplifyPreserveTopology(a.geometry, 0.015))
                WHEN d.subtype = 'county' THEN ST_AsText(ST_SimplifyPreserveTopology(a.geometry, 0.004))
                ELSE ST_AsText(ST_SimplifyPreserveTopology(a.geometry, 0.0008))
            END AS wkt
        FROM read_parquet('{div_uri}', filename=false) d
        LEFT JOIN areas a ON a.division_id = d.id AND a.rn = 1
        WHERE d.subtype IN ('country', 'region', 'dependency', 'county', 'locality', 'localadmin', 'macrohood', 'neighborhood', 'microhood')
          AND d.names.primary IS NOT NULL
          AND TRIM(d.names.primary) != ''
    ) TO '{tmp_parquet}' (FORMAT PARQUET, COMPRESSION ZSTD);
    """
    con.execute(sql)
    con.close()
    tmp_parquet.replace(out_parquet)
    print(
        f"[divisions:global] cached in {time.perf_counter()-t0:.1f}s "
        f"({out_parquet.stat().st_size / (1024*1024):.1f} MB)",
        flush=True,
    )
    return out_parquet


def stage_global_geonames_once(staging_root: Path, force: bool = False) -> Path | None:
    """Download GeoNames `allCountries.zip` ONCE globally (~400 MB, ~10s on 5 Gbps) and filter
    to authoritative world landmarks, monuments, towers, train stations, airports, universities,
    parks, bridges, and natural features into a compact local Parquet (~40 MB). Every shard then
    slices its local `geonames.tsv` from NVMe in ~0.05s."""
    out_parquet = staging_root / "_global_geonames_landmarks.parquet"
    if out_parquet.exists() and out_parquet.stat().st_size > 1_000_000 and not force:
        print(
            f"[geonames:global] using cached {out_parquet} "
            f"({out_parquet.stat().st_size / (1024*1024):.1f} MB)",
            flush=True,
        )
        return out_parquet

    import urllib.request
    import zipfile

    staging_root.mkdir(parents=True, exist_ok=True)
    zip_path = staging_root / "_global_geonames_allCountries.zip"
    t0 = time.perf_counter()
    if force or not zip_path.exists() or zip_path.stat().st_size < 100_000_000:
        url = "https://download.geonames.org/export/dump/allCountries.zip"
        print(f"[geonames:global] downloading {url} -> {zip_path} ...", flush=True)
        tmp_zip = zip_path.with_suffix(".tmp.zip")
        try:
            urllib.request.urlretrieve(url, tmp_zip)
            tmp_zip.replace(zip_path)
            print(
                f"[geonames:global] downloaded {zip_path.stat().st_size / (1024*1024):.1f} MB "
                f"in {time.perf_counter()-t0:.1f}s",
                flush=True,
            )
        except Exception as exc:
            print(f"[geonames:global] warning: download failed ({exc}); continuing without global GeoNames", flush=True)
            return None

    t1 = time.perf_counter()
    filtered_tsv = staging_root / "_global_geonames_landmarks.tmp.tsv"
    keep_t = {"MT", "PK", "VLC", "VAL", "ISL", "ISLS", "BCH", "CAPE", "CONE", "CNYN", "CRTR", "MTS", "PEN", "PT"}
    keep_h = {"BAY", "LK", "HBR", "LGN", "COVE", "FLLS", "STRT"}
    keep_l = {"PRK", "RES", "RESN", "RESW", "AMUS"}
    keep_s = {
        "UNIV", "AIRP", "BDG", "PIER", "MNMT", "STDM", "MUS", "OBS", "LTHSE",
        "TOWR", "OPRA", "RSTN", "MTRO", "PAL", "CSTL", "GATE", "ARCH", "SQR", "ZOO", "THTR",
    }
    notable_s = {
        "CH", "CTHD", "MSQE", "TMPL", "SHRN", "CAPI", "GOVL", "RUIN", "AMTH",
        "PYR", "BLDG", "FT", "HSTS", "CTRCM", "ADMF",
    }
    kept = 0
    with zipfile.ZipFile(zip_path, "r") as zf, zf.open("allCountries.txt", "r") as src, open(filtered_tsv, "wb") as dst:
        for raw_line in src:
            parts = raw_line.split(b"\t")
            if len(parts) < 15:
                continue
            fc = parts[6].decode("ascii", "ignore")
            fcode = parts[7].decode("ascii", "ignore")
            ok = (
                (fc == "S" and fcode in keep_s)
                or (fc == "L" and fcode in keep_l)
                or (fc == "T" and fcode in keep_t)
                or (fc == "H" and fcode in keep_h)
            )
            if not ok and fc == "S" and fcode in notable_s:
                alt_cnt = parts[3].count(b",") + (1 if parts[3] else 0)
                if alt_cnt >= 5:
                    ok = True
                elif fcode in ("CTRCM", "ADMF", "CAPI"):
                    nl = parts[1].lower()
                    if any(k in nl for k in (b"reichstag", b"parliament", b"capitol", b"bundestag")):
                        ok = True
            if ok:
                dst.write(raw_line)
                kept += 1

    tmp_parquet = out_parquet.with_suffix(".tmp.parquet")
    con = make_duckdb(threads=12)
    con.execute(
        f"""
        COPY (
            SELECT
                column00 AS geonameid,
                column01 AS name,
                column02 AS asciiname,
                COALESCE(column03, '') AS alternatenames,
                TRY_CAST(column04 AS DOUBLE) AS lat,
                TRY_CAST(column05 AS DOUBLE) AS lon,
                column06 AS fclass,
                column07 AS fcode,
                COALESCE(column08, '') AS country,
                COALESCE(column09, '') AS cc2,
                COALESCE(column10, '') AS admin1,
                COALESCE(column11, '') AS admin2,
                COALESCE(column12, '') AS admin3,
                COALESCE(column13, '') AS admin4,
                COALESCE(column14, '0') AS population
            FROM read_csv('{filtered_tsv}', delim='\t', header=false, quote='', escape='', all_varchar=true, ignore_errors=true)
            WHERE TRY_CAST(column04 AS DOUBLE) IS NOT NULL
              AND TRY_CAST(column05 AS DOUBLE) IS NOT NULL
        ) TO '{tmp_parquet}' (FORMAT PARQUET, COMPRESSION ZSTD);
        """
    )
    con.close()
    filtered_tsv.unlink(missing_ok=True)
    tmp_parquet.replace(out_parquet)
    print(
        f"[geonames:global] filtered {kept:,} authoritative world landmarks -> {out_parquet} "
        f"({out_parquet.stat().st_size / (1024*1024):.1f} MB) in {time.perf_counter()-t1:.1f}s",
        flush=True,
    )
    return out_parquet


def country_sql_filter(shard: dict, col: str = "country") -> str:
    if "countries" in shard and shard["countries"]:
        vals = ", ".join(f"'{c}'" for c in shard["countries"])
        return f"AND {col} IN ({vals})"
    if shard.get("country"):
        return f"AND {col} = '{shard['country']}'"
    return ""


def stage_shard_extracts(
    shard: dict,
    release: str,
    global_div_parquet: Path,
    global_gn_parquet: Path | None,
    staging_root: Path,
    with_buildings: bool,
    force: bool,
    duckdb_threads: int,
) -> Path:
    sid = shard["id"]
    min_lat, min_lon, max_lat, max_lon = shard["bbox"]
    sdir = staging_root / sid
    sdir.mkdir(parents=True, exist_ok=True)

    div_tsv = sdir / "divisions.tsv"
    gn_tsv = sdir / "geonames.tsv"
    roads_tsv = sdir / "roads.tsv"
    addr_csv = sdir / "addresses.csv"
    pc_tsv = sdir / "postcodes.tsv"
    places_tsv = sdir / "places.tsv"
    bld_tsv = sdir / "buildings.tsv"

    con = make_duckdb(threads=duckdb_threads)
    c_filt = country_sql_filter(shard, "country")

    # 1. Divisions (instant local NVMe slice from global_div_parquet!)
    if force or not div_tsv.exists() or div_tsv.stat().st_size == 0:
        tmp = div_tsv.with_suffix(".tmp.tsv")
        con.execute(
            f"""
            COPY (
                SELECT id, subtype, name, alt_names, shortcode, country, region, population, lat, lon, wkt
                FROM read_parquet('{global_div_parquet}')
                WHERE (
                    subtype = 'country' {c_filt}
                ) OR (
                    lat >= {min_lat - 0.15} AND lat <= {max_lat + 0.15}
                    AND lon >= {min_lon - 0.15} AND lon <= {max_lon + 0.15}
                    {c_filt}
                )
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(div_tsv)

    # 1b. Authoritative GeoNames global landmarks (instant local NVMe slice from global_gn_parquet!)
    if global_gn_parquet is not None and (force or not gn_tsv.exists() or gn_tsv.stat().st_size == 0):
        tmp = gn_tsv.with_suffix(".tmp.tsv")
        con.execute(
            f"""
            COPY (
                SELECT geonameid, name, asciiname, alternatenames, lat, lon, fclass, fcode,
                       country, cc2, admin1, admin2, admin3, admin4, population
                FROM read_parquet('{global_gn_parquet}')
                WHERE lat >= {min_lat} AND lat <= {max_lat}
                  AND lon >= {min_lon} AND lon <= {max_lon}
                  {c_filt}
            ) TO '{tmp}' (HEADER false, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(gn_tsv)

    # 2. Overture Roads (`theme=transportation/type=segment`)
    if force or not roads_tsv.exists() or roads_tsv.stat().st_size == 0:
        t0 = time.perf_counter()
        tmp = roads_tsv.with_suffix(".tmp.tsv")
        road_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=transportation/type=segment/*.parquet"
        con.execute(
            f"""
            COPY (
                SELECT
                    REPLACE(REPLACE(TRIM(names.primary), CHR(9), ' '), CHR(10), ' ') AS name,
                    REPLACE(REPLACE(TRIM(
                        ARRAY_TO_STRING(
                            LIST_FILTER(
                                [
                                    COALESCE(names.common['en'], ''),
                                    COALESCE(LIST_EXTRACT(routes, 1).ref, ''),
                                    COALESCE(LIST_EXTRACT(routes, 1).name, '')
                                ],
                                x -> x != '' AND x != names.primary
                            ),
                            '|'
                        )
                    ), CHR(9), ' '), CHR(10), ' ') AS alt_names,
                    COALESCE(class, 'residential') AS class,
                    ROUND(ST_Y(ST_Centroid(geometry)), 6) AS lat,
                    ROUND(ST_X(ST_Centroid(geometry)), 6) AS lon,
                    ST_AsText(ST_SimplifyPreserveTopology(geometry, 0.00008)) AS wkt
                FROM read_parquet('{road_uri}', filename=false)
                WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
                  AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
                  AND subtype = 'road'
                  AND COALESCE(class, '') NOT IN ('track', 'path', 'footway', 'cycleway', 'steps', 'bridleway')
                  AND names.primary IS NOT NULL
                  AND TRIM(names.primary) != ''
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(roads_tsv)
        print(
            f"  [{sid}] roads -> {roads_tsv.stat().st_size/(1024*1024):.1f} MB ({time.perf_counter()-t0:.1f}s)",
            flush=True,
        )

    # 3. Overture Addresses (`theme=addresses/type=address`)
    if force or not addr_csv.exists() or addr_csv.stat().st_size == 0:
        t0 = time.perf_counter()
        tmp = addr_csv.with_suffix(".tmp.csv")
        addr_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=addresses/type=address/*.parquet"
        reg_label = shard.get("region", shard.get("country", ""))
        con.execute(
            f"""
            COPY (
                SELECT
                    ROUND(AVG(ST_X(geometry)), 6) AS LON,
                    ROUND(AVG(ST_Y(geometry)), 6) AS LAT,
                    ANY_VALUE(TRIM(number)) AS NUMBER,
                    ANY_VALUE(TRIM(street)) AS STREET,
                    '' AS UNIT,
                    ANY_VALUE(COALESCE(TRIM(postal_city), '')) AS CITY,
                    '' AS DISTRICT,
                    '{reg_label}' AS REGION,
                    COALESCE(TRIM(postcode), '') AS POSTCODE,
                    '' AS ID,
                    '' AS HASH
                FROM read_parquet('{addr_uri}', filename=false)
                WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
                  AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
                  {c_filt}
                  AND number IS NOT NULL AND TRIM(number) != ''
                  AND street IS NOT NULL AND TRIM(street) != ''
                  AND LENGTH(TRIM(number)) <= 12
                GROUP BY
                    COALESCE(TRIM(postcode), ''),
                    LOWER(TRIM(street)),
                    LOWER(TRIM(number))
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
            """
        )
        tmp.replace(addr_csv)
        print(
            f"  [{sid}] addresses -> {addr_csv.stat().st_size/(1024*1024):.1f} MB ({time.perf_counter()-t0:.1f}s)",
            flush=True,
        )

    # 4. Synthesize local PostalCode polygons directly from cached `addresses.csv` (~0.1s on NVMe!)
    if force or not pc_tsv.exists() or pc_tsv.stat().st_size == 0:
        tmp = pc_tsv.with_suffix(".tmp.tsv")
        cc = shard.get("country", "XX")
        con.execute(
            f"""
            COPY (
                SELECT
                    TRIM(POSTCODE) AS postcode,
                    ANY_VALUE(COALESCE(TRIM(CITY), '')) AS city,
                    '{cc}' AS country,
                    ROUND(AVG(CAST(LAT AS DOUBLE)), 6) AS lat,
                    ROUND(AVG(CAST(LON AS DOUBLE)), 6) AS lon,
                    ROUND(MIN(CAST(LAT AS DOUBLE)), 6) AS min_lat,
                    ROUND(MIN(CAST(LON AS DOUBLE)), 6) AS min_lon,
                    ROUND(MAX(CAST(LAT AS DOUBLE)), 6) AS max_lat,
                    ROUND(MAX(CAST(LON AS DOUBLE)), 6) AS max_lon,
                    COUNT(*) AS count
                FROM read_csv('{addr_csv}', header=true, all_varchar=true)
                WHERE POSTCODE IS NOT NULL AND LENGTH(TRIM(POSTCODE)) >= 3
                GROUP BY TRIM(POSTCODE)
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(pc_tsv)

    # 5. Overture Places (`theme=places/type=place`) with dual-script English alt_names
    if force or not places_tsv.exists() or places_tsv.stat().st_size == 0:
        t0 = time.perf_counter()
        tmp = places_tsv.with_suffix(".tmp.tsv")
        place_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=places/type=place/*.parquet"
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
                FROM read_parquet('{place_uri}', filename=false)
                WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
                  AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
                  AND COALESCE(operating_status, 'open') = 'open'
                  AND (
                      confidence >= 0.78
                      OR (
                          confidence >= 0.45
                          AND (
                              LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%school%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%college%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%university%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%hospital%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%clinic%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%medical%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%health%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%care%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%library%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%government%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%airport%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%park%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%museum%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%station%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%monument%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%landmark%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%attraction%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%historic%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%tower%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%bridge%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%opera%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%stadium%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%palace%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%castle%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%cathedral%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%temple%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%shrine%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%square%'
                              OR LOWER(COALESCE(taxonomy.primary, basic_category, '')) LIKE '%plaza%'
                          )
                      )
                  )
                  AND names.primary IS NOT NULL
                  AND LENGTH(TRIM(names.primary)) >= 2
                  AND LENGTH(TRIM(names.primary)) <= 80
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(places_tsv)
        print(
            f"  [{sid}] places -> {places_tsv.stat().st_size/(1024*1024):.1f} MB ({time.perf_counter()-t0:.1f}s)",
            flush=True,
        )

    # 6. Optional Overture Buildings (`theme=buildings/type=building`)
    if with_buildings and (force or not bld_tsv.exists() or bld_tsv.stat().st_size == 0):
        t0 = time.perf_counter()
        tmp = bld_tsv.with_suffix(".tmp.tsv")
        bld_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=buildings/type=building/*.parquet"
        con.execute(
            f"""
            COPY (
                SELECT
                    ROUND(ST_Y(ST_Centroid(geometry)), 6) AS lat,
                    ROUND(ST_X(ST_Centroid(geometry)), 6) AS lon,
                    ROUND(ST_Area_Spheroid(ST_FlipCoordinates(geometry)), 1) AS area_m2
                FROM read_parquet('{bld_uri}', filename=false)
                WHERE bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon}
                  AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat}
                  AND geometry IS NOT NULL
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        )
        tmp.replace(bld_tsv)
        print(
            f"  [{sid}] buildings -> {bld_tsv.stat().st_size/(1024*1024):.1f} MB ({time.perf_counter()-t0:.1f}s)",
            flush=True,
        )

    con.close()
    return sdir


def build_shard_sqlite(
    shard: dict,
    sdir: Path,
    out_root: Path,
    with_buildings: bool,
    force: bool,
) -> tuple[str, float, float]:
    sid = shard["id"]
    shard_out_dir = out_root / "shards" / sid
    shard_out_dir.mkdir(parents=True, exist_ok=True)
    core_db = shard_out_dir / "core.db"

    t0 = time.perf_counter()
    if force or not core_db.exists() or core_db.stat().st_size < 4096:
        min_lat, min_lon, max_lat, max_lon = shard["bbox"]
        cmd = [
            str(TEXSPACE_BIN),
            "build",
            "--out",
            str(core_db),
            "--overture-divisions",
            str(sdir / "divisions.tsv"),
            "--overture-roads",
            str(sdir / "roads.tsv"),
            "--overture-postcodes",
            str(sdir / "postcodes.tsv"),
            "--overture-places",
            str(sdir / "places.tsv"),
            "--oa",
            str(sdir / "addresses.csv"),
            f"--bbox={min_lat},{min_lon},{max_lat},{max_lon}",
            "--no-audit",
        ]
        # Authoritative global GeoNames landmarks (sliced per shard from _global_geonames_landmarks.parquet)
        if (sdir / "geonames.tsv").exists() and (sdir / "geonames.tsv").stat().st_size > 0:
            cmd += ["--geonames", str(sdir / "geonames.tsv")]
        # Enrich CA & HI automatically with our authoritative local county/SF feeds when available!
        if sid == "us_ca":
            for extra_oa in [ROOT / "data/subset/oa/us_ca_san_francisco.csv"]:
                if extra_oa.exists():
                    cmd += ["--oa", str(extra_oa)]
            if not (sdir / "geonames.tsv").exists() and (ROOT / "data/subset/geonames.tsv").exists():
                cmd += ["--geonames", str(ROOT / "data/subset/geonames.tsv")]
        elif sid == "us_hi":
            for extra_oa in [ROOT / "data/subset/oa/hawaii_county_addresses.csv"]:
                if extra_oa.exists():
                    cmd += ["--oa", str(extra_oa)]
            if not (sdir / "geonames.tsv").exists() and (ROOT / "data/subset/geonames.tsv").exists():
                cmd += ["--geonames", str(ROOT / "data/subset/geonames.tsv")]

        res = subprocess.run(cmd, capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(f"texspace build failed for {sid}:\n{res.stderr}\n{res.stdout}")

        # Attach local SF / Honolulu parcel sidecars if building us_ca / us_hi!
        if sid == "us_ca" and (ROOT / "data/raw/parcels/sf_parcels.csv").exists():
            subprocess.run(
                [
                    str(TEXSPACE_BIN),
                    "build-parcels",
                    "--core",
                    str(core_db),
                    "--parcels",
                    str(ROOT / "data/raw/parcels/sf_parcels.csv"),
                    "--out",
                    str(shard_out_dir / "parcels.db"),
                ],
                check=True,
                capture_output=True,
            )
        elif sid == "us_hi" and (ROOT / "data/raw/parcels/hi_honolulu_sample.geojson").exists():
            subprocess.run(
                [
                    str(TEXSPACE_BIN),
                    "build-parcels",
                    "--core",
                    str(core_db),
                    "--parcels",
                    str(ROOT / "data/raw/parcels/hi_honolulu_sample.geojson"),
                    "--out",
                    str(shard_out_dir / "parcels.db"),
                ],
                check=True,
                capture_output=True,
            )

    if with_buildings:
        bld_tsv = sdir / "buildings.tsv"
        bld_db = shard_out_dir / "buildings.db"
        if bld_tsv.exists() and (force or not bld_db.exists()):
            subprocess.run(
                [
                    str(TEXSPACE_BIN),
                    "build-buildings",
                    "--buildings",
                    str(bld_tsv),
                    "--out",
                    str(bld_db),
                ],
                check=True,
                capture_output=True,
            )

    size_mb = core_db.stat().st_size / (1024 * 1024)
    return sid, size_mb, time.perf_counter() - t0


def main() -> None:
    parser = argparse.ArgumentParser(description="Build global multi-shard texspace index from Overture Maps")
    parser.add_argument("--manifest", default=str(MANIFEST_PATH))
    parser.add_argument("--scope", default="pilot", choices=["pilot", "us", "tier1", "planet"])
    parser.add_argument("--shards", default="", help="Optional comma-separated explicit shard IDs (overrides --scope)")
    parser.add_argument("--out", default="data/global", help="Output partitioned index root (contains shards/, staging/, router.db)")
    parser.add_argument("--workers", type=int, default=4, help="Concurrent DuckDB S3 staging workers")
    parser.add_argument("--build-workers", type=int, default=3, help="Concurrent Rust SQLite shard builds")
    parser.add_argument("--duckdb-threads", type=int, default=4, help="Threads per DuckDB worker")
    parser.add_argument("--with-buildings", action="store_true", help="Also build per-shard buildings.db sidecars")
    parser.add_argument("--stage-only", action="store_true", help="Only stage Overture extracts without building SQLite shards")
    parser.add_argument("--build-only", action="store_true", help="Only build SQLite shards from already-staged extracts (offline)")
    parser.add_argument("--force", action="store_true", help="Re-stage and rebuild even if outputs already exist")
    parser.add_argument("--clean-temp", action="store_true", help="Opt-in: delete staged TSV/CSV after shard builds (default: keep cached)")
    args = parser.parse_args()

    manifest = json.loads(Path(args.manifest).read_text())
    release = manifest["release"]
    all_shards = manifest["shards"]

    if args.shards.strip():
        wanted = {s.strip() for s in args.shards.split(",") if s.strip()}
        selected = [s for s in all_shards if s["id"] in wanted]
    else:
        selected = [s for s in all_shards if shard_matches_scope(s, args.scope)]

    if not selected:
        raise SystemExit(f"No shards matched scope={args.scope!r} / shards={args.shards!r}")

    out_root = Path(args.out)
    staging_root = out_root / "staging"
    staging_root.mkdir(parents=True, exist_ok=True)

    t_all = time.perf_counter()
    print(
        f"[build_global] scope={args.scope} | shards={len(selected)} | release={release} | "
        f"out={out_root} | workers={args.workers} | keep_staging={not args.clean_temp}",
        flush=True,
    )

    if not args.build_only:
        global_div = stage_global_divisions_once(release, staging_root, force=args.force)
        global_gn = stage_global_geonames_once(staging_root, force=args.force)

        print(f"\n[stage 1/3] Staging {len(selected)} shards from Overture S3 ({args.workers} workers)...", flush=True)
        with ThreadPoolExecutor(max_workers=args.workers) as ex:
            futs = {
                ex.submit(
                    stage_shard_extracts,
                    sh,
                    release,
                    global_div,
                    global_gn,
                    staging_root,
                    args.with_buildings,
                    args.force,
                    args.duckdb_threads,
                ): sh["id"]
                for sh in selected
            }
            done_cnt = 0
            for fut in as_completed(futs):
                sid = futs[fut]
                fut.result()
                done_cnt += 1
                print(f"[staged {done_cnt}/{len(selected)}] {sid} OK", flush=True)

    if args.stage_only:
        print(f"\n[build_global] staging complete in {time.perf_counter()-t_all:.1f}s")
        return

    if not TEXSPACE_BIN.exists():
        raise SystemExit(f"Missing release binary {TEXSPACE_BIN}; run `cargo build --release --offline` first.")

    # Build SQLite shards in parallel across logical cores
    build_workers = min(args.build_workers, max(1, len(selected)))
    print(f"\n[stage 2/3] Building {len(selected)} SQLite shards ({build_workers} concurrent builds)...", flush=True)
    total_mb = 0.0
    with ThreadPoolExecutor(max_workers=build_workers) as ex:
        futs = {
            ex.submit(
                build_shard_sqlite,
                sh,
                staging_root / sh["id"],
                out_root,
                args.with_buildings,
                args.force,
            ): sh["id"]
            for sh in selected
        }
        done_cnt = 0
        for fut in as_completed(futs):
            sid, mb, dt = fut.result()
            total_mb += mb
            done_cnt += 1
            print(f"[built {done_cnt}/{len(selected)}] {sid}: {mb:.1f} MB in {dt:.1f}s", flush=True)
            if args.clean_temp:
                shutil.rmtree(staging_root / sid, ignore_errors=True)

    # Build global Router v3 across all shards present under `<out>/shards/`
    print(f"\n[stage 3/3] Building Router v3 (RoaringBitmap + prominence + admin trigrams) -> {out_root / 'router.db'} ...", flush=True)
    router_res = subprocess.run(
        [str(TEXSPACE_BIN), "build-router", "--dir", str(out_root)],
        check=True,
        text=True,
    )
    _ = router_res
    print(
        f"\n[build_global] DONE in {time.perf_counter()-t_all:.1f}s — "
        f"{len(selected)} shards built ({total_mb:.1f} MB core total) -> {out_root}",
        flush=True,
    )


if __name__ == "__main__":
    main()
