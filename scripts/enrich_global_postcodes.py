#!/usr/bin/env python3
"""
Download & cache authoritative global postal codes ONCE:
  1. GeoNames Global Postal Codes (`allCountries.zip`, ~16 MB, ~1.8M postal codes across 100+ countries:
     US ZIPs, Japan 7-digit, India PINs, Europe, Canada, Australia, LatAm, Asia, Africa).
  2. UK Ordnance Survey Code-Point Open (~25 MB, ~1.7M full UK postcodes e.g. `SW1A 2AA`, `NW1 6XE`,
     accurate to ~15 meters, converted from EPSG:27700 -> WGS84 via DuckDB).

Merges missing postal codes into every shard's `data/global/staging/<shard_id>/postcodes.tsv`
(preserving tighter address-derived bounding boxes where Overture addresses already exist, and
filling 100% of gaps in UK, Japan, India, China, US sparse ZIPs, Europe, LatAm, and Africa).
"""

from __future__ import annotations

import json
import time
import urllib.request
import zipfile
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
STAGING_ROOT = ROOT / "data" / "global" / "staging"


def download_once(url: str, dest: Path, min_bytes: int = 100_000) -> bool:
    if dest.exists() and dest.stat().st_size >= min_bytes:
        print(f"[cache] using {dest} ({dest.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return True
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    t0 = time.perf_counter()
    print(f"[download] {url} -> {dest} ...", flush=True)
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "texspace3-global-builder/1.0"})
        with urllib.request.urlopen(req, timeout=120) as resp, open(tmp, "wb") as out:
            while True:
                chunk = resp.read(1 << 20)
                if not chunk:
                    break
                out.write(chunk)
        tmp.replace(dest)
        print(
            f"[download] saved {dest.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s",
            flush=True,
        )
        return True
    except Exception as exc:
        print(f"[warn] download failed for {url}: {exc}", flush=True)
        tmp.unlink(missing_ok=True)
        return False


def build_global_postcodes_parquet(staging_root: Path) -> Path:
    out_pq = staging_root / "_global_postcodes.parquet"
    gn_zip = staging_root / "_geonames_postal_allCountries.zip"
    uk_zip = staging_root / "_uk_codepoint_open.zip"

    has_gn = download_once("https://download.geonames.org/export/zip/allCountries.zip", gn_zip, 5_000_000)
    has_uk = download_once(
        "https://api.os.uk/downloads/v1/products/CodePointOpen/downloads?area=GB&format=CSV&redirect",
        uk_zip,
        5_000_000,
    )

    con = duckdb.connect()
    try:
        con.execute("LOAD spatial;")
    except Exception:
        con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("SET threads=12;")

    parts_sql = []

    if has_gn:
        gn_txt = staging_root / "_geonames_postal_allCountries.txt"
        if not gn_txt.exists() or gn_txt.stat().st_size < 10_000_000:
            with zipfile.ZipFile(gn_zip) as zf, zf.open("allCountries.txt") as src, open(gn_txt, "wb") as dst:
                dst.write(src.read())
        # GeoNames postal columns:
        # 0:country, 1:postal_code, 2:place_name, 3:admin1, 4:code1, 5:admin2, 6:code2, 7:admin3, 8:code3, 9:lat, 10:lon, 11:accuracy
        parts_sql.append(
            f"""
            SELECT
                TRIM(column01) AS postcode,
                ANY_VALUE(COALESCE(TRIM(column02), '')) AS city,
                TRIM(column00) AS country,
                ROUND(AVG(TRY_CAST(column09 AS DOUBLE)), 6) AS lat,
                ROUND(AVG(TRY_CAST(column10 AS DOUBLE)), 6) AS lon,
                ROUND(MIN(TRY_CAST(column09 AS DOUBLE)), 6) AS min_lat,
                ROUND(MIN(TRY_CAST(column10 AS DOUBLE)), 6) AS min_lon,
                ROUND(MAX(TRY_CAST(column09 AS DOUBLE)), 6) AS max_lat,
                ROUND(MAX(TRY_CAST(column10 AS DOUBLE)), 6) AS max_lon,
                COUNT(*) AS cnt
            FROM read_csv('{gn_txt}', delim='\t', header=false, quote='', escape='', all_varchar=true, ignore_errors=true)
            WHERE TRY_CAST(column09 AS DOUBLE) IS NOT NULL
              AND TRY_CAST(column10 AS DOUBLE) IS NOT NULL
              AND LENGTH(TRIM(column01)) >= 3
              AND LENGTH(TRIM(column01)) <= 12
            GROUP BY TRIM(column00), TRIM(column01)
            """
        )

    if has_uk:
        uk_dir = staging_root / "_uk_codepoint_csv"
        if not uk_dir.exists() or not any(uk_dir.glob("*.csv")):
            uk_dir.mkdir(parents=True, exist_ok=True)
            with zipfile.ZipFile(uk_zip) as zf:
                for name in zf.namelist():
                    if name.lower().startswith("data/csv/") and name.lower().endswith(".csv"):
                        target = uk_dir / Path(name).name
                        with zf.open(name) as src, open(target, "wb") as dst:
                            dst.write(src.read())
        # Code-Point Open CSV columns: 0=Postcode, 1=Positional_quality_indicator, 2=Eastings, 3=Northings, ...
        if any(uk_dir.glob("*.csv")):
            parts_sql.append(
                f"""
                SELECT
                    postcode,
                    '' AS city,
                    'GB' AS country,
                    ROUND(ST_Y(geom), 6) AS lat,
                    ROUND(ST_X(geom), 6) AS lon,
                    ROUND(ST_Y(geom), 6) AS min_lat,
                    ROUND(ST_X(geom), 6) AS min_lon,
                    ROUND(ST_Y(geom), 6) AS max_lat,
                    ROUND(ST_X(geom), 6) AS max_lon,
                    10 AS cnt
                FROM (
                    SELECT
                        TRIM(REGEXP_REPLACE(column0, '\\s+', ' ')) AS postcode,
                        ST_Transform(
                            ST_Point(TRY_CAST(column2 AS DOUBLE), TRY_CAST(column3 AS DOUBLE)),
                            'EPSG:27700',
                            'EPSG:4326',
                            true
                        ) AS geom
                    FROM read_csv('{uk_dir}/*.csv', header=false, all_varchar=true, ignore_errors=true)
                    WHERE TRY_CAST(column2 AS DOUBLE) IS NOT NULL
                      AND TRY_CAST(column3 AS DOUBLE) IS NOT NULL
                      AND LENGTH(TRIM(column0)) >= 5
                ) raw_uk
                WHERE ST_Y(geom) BETWEEN 49.0 AND 61.5
                  AND ST_X(geom) BETWEEN -9.0 AND 2.5
                """
            )

    if not parts_sql:
        raise SystemExit("Neither GeoNames postal codes nor UK Code-Point Open could be downloaded.")

    t0 = time.perf_counter()
    tmp_pq = out_pq.with_suffix(".tmp.parquet")
    union_sql = " UNION ALL ".join(parts_sql)
    con.execute(
        f"""
        COPY (
            SELECT
                postcode,
                ANY_VALUE(city) AS city,
                country,
                ROUND(AVG(lat), 6) AS lat,
                ROUND(AVG(lon), 6) AS lon,
                ROUND(MIN(min_lat), 6) AS min_lat,
                ROUND(MIN(min_lon), 6) AS min_lon,
                ROUND(MAX(max_lat), 6) AS max_lat,
                ROUND(MAX(max_lon), 6) AS max_lon,
                SUM(cnt) AS count
            FROM ({union_sql})
            GROUP BY country, postcode
        ) TO '{tmp_pq}' (FORMAT PARQUET, COMPRESSION ZSTD);
        """
    )
    cnt = con.execute(f"SELECT COUNT(*) FROM read_parquet('{tmp_pq}')").fetchone()[0]
    con.close()
    tmp_pq.replace(out_pq)
    print(
        f"[postcodes:global] cached {cnt:,} authoritative global postal codes -> {out_pq} "
        f"({out_pq.stat().st_size / (1024*1024):.1f} MB) in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )
    return out_pq


def country_sql_filter(shard: dict) -> str:
    if "countries" in shard and shard["countries"]:
        vals = ", ".join(f"'{c}'" for c in shard["countries"])
        return f"AND country IN ({vals})"
    if shard.get("country"):
        return f"AND country = '{shard['country']}'"
    return ""


def merge_into_shards(global_pq: Path, staging_root: Path) -> list[str]:
    manifest = json.loads(MANIFEST_PATH.read_text())
    con = duckdb.connect()
    con.execute("SET threads=12;")
    enriched_shards: list[str] = []
    t0 = time.perf_counter()

    for sh in manifest["shards"]:
        sid = sh["id"]
        sdir = staging_root / sid
        if not sdir.exists():
            continue
        pc_tsv = sdir / "postcodes.tsv"
        min_lat, min_lon, max_lat, max_lon = sh["bbox"]
        c_filt = country_sql_filter(sh)

        before_rows = 0
        if pc_tsv.exists() and pc_tsv.stat().st_size > 100:
            before_rows = sum(1 for _ in open(pc_tsv, "rb")) - 1

        tmp = pc_tsv.with_suffix(".merged.tsv")
        if before_rows > 0:
            sql = f"""
            COPY (
                WITH existing AS (
                    SELECT
                        TRIM(postcode) AS postcode,
                        COALESCE(TRIM(city), '') AS city,
                        COALESCE(TRIM(country), '') AS country,
                        TRY_CAST(lat AS DOUBLE) AS lat,
                        TRY_CAST(lon AS DOUBLE) AS lon,
                        TRY_CAST(min_lat AS DOUBLE) AS min_lat,
                        TRY_CAST(min_lon AS DOUBLE) AS min_lon,
                        TRY_CAST(max_lat AS DOUBLE) AS max_lat,
                        TRY_CAST(max_lon AS DOUBLE) AS max_lon,
                        TRY_CAST(count AS BIGINT) AS count,
                        1 AS prio
                    FROM read_csv('{pc_tsv}', delim='\t', header=true, quote='', escape='', all_varchar=true, ignore_errors=true)
                    WHERE TRY_CAST(lat AS DOUBLE) IS NOT NULL
                ),
                added AS (
                    SELECT
                        postcode, city, country, lat, lon, min_lat, min_lon, max_lat, max_lon, count,
                        2 AS prio
                    FROM read_parquet('{global_pq}')
                    WHERE lat >= {min_lat} AND lat <= {max_lat}
                      AND lon >= {min_lon} AND lon <= {max_lon}
                      {c_filt}
                ),
                combined AS (
                    SELECT *, ROW_NUMBER() OVER (PARTITION BY LOWER(REPLACE(postcode, ' ', '')) ORDER BY prio ASC, count DESC) AS rn
                    FROM (SELECT * FROM existing UNION ALL SELECT * FROM added)
                )
                SELECT postcode, city, country, lat, lon, min_lat, min_lon, max_lat, max_lon, count
                FROM combined
                WHERE rn = 1
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        else:
            sql = f"""
            COPY (
                SELECT postcode, city, country, lat, lon, min_lat, min_lon, max_lat, max_lon, count
                FROM read_parquet('{global_pq}')
                WHERE lat >= {min_lat} AND lat <= {max_lat}
                  AND lon >= {min_lon} AND lon <= {max_lon}
                  {c_filt}
            ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """
        con.execute(sql)
        after_rows = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(pc_tsv)
        if after_rows > before_rows:
            enriched_shards.append(sid)
            if after_rows - before_rows >= 500 or sid.startswith(("gb_", "us_nv", "us_pa", "jp_", "in_")):
                print(f"  [{sid}] postcodes: {before_rows:,} -> {after_rows:,} (+{after_rows - before_rows:,})", flush=True)

    con.close()
    print(f"[postcodes:merge] enriched {len(enriched_shards)} shards in {time.perf_counter()-t0:.1f}s", flush=True)
    return enriched_shards


def main() -> None:
    pq = build_global_postcodes_parquet(STAGING_ROOT)
    merge_into_shards(pq, STAGING_ROOT)


if __name__ == "__main__":
    main()
