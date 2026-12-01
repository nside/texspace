#!/usr/bin/env python3
"""Download, normalize, deduplicate, and stage authoritative open government address registries
into per-shard OpenAddresses CSVs (`data/global/staging/<shard>/extra_<source>.csv`).

Supported `--sources` (all public domain / OGL / CC-BY / ODbL):
  - `nad`      : USDOT National Address Database Release 24 (99.2M official US rooftops, Public Domain)
  - `statcan`  : Statistics Canada Open Database of Addresses v1 (9 provinces, OGL-Canada)
  - `uk_ppd`   : HM Land Registry Price Paid Data (29M sales) joined with OS Code-Point Open (15m centroids, OGL)
  - `gnaf`     : Geoscape Australia G-NAF Nov 2026 (16M official AU rooftops including ranges, CC-BY)
  - `cnefe`    : Brazil IBGE CNEFE 2022 Census (all 27 UFs, missing rooftops + 8-digit CEPs, Public Domain)
  - `osm_extra`: Geofabrik OSM PBFs for DE (BW, NW, HE, NI, SN), GB, IE+NI, and South Korea (ODbL)

Each source cleans up its large extracted temporary files immediately after writing compact
per-shard CSVs so local disk usage stays bounded.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import shutil
import subprocess
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
UA = "Mozilla/5.0 (compatible; texspace-open-registries/1.0; +https://texspace.dev)"

NAD_URL = "https://data.transportation.gov/download/fc2s-wawr/application%2Fzip"
UK_PPD_URL = "http://prod.publicdata.landregistry.gov.uk.s3-website-eu-west-1.amazonaws.com/pp-complete.csv"
GNAF_URL = "https://data.gov.au/data/dataset/19432f89-dc3a-4ef3-b943-5326ef1dbecc/resource/f489b44e-2ed5-4937-81e2-7d6808f9ac80/download/g-naf_nov26_allstates_gda2020_psv_121.zip"

STATCAN_PROVS: dict[str, tuple[str, str]] = {
    "ON": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_ON_v1.zip", "ca_on"),
    "BC": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_BC_v1.zip", "ca_bc"),
    "QC": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_QC_v1.zip", "ca_qc"),
    "AB": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_AB_v1.zip", "ca_west"),
    "SK": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_SK_v1.zip", "ca_west"),
    "MB": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_MB_v1.zip", "ca_west"),
    "NB": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_NB_v1.zip", "ca_east"),
    "NS": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_NS_v1.zip", "ca_east"),
    "PE": ("https://www150.statcan.gc.ca/n1/en/pub/46-26-0001/2021001/ODA_PE_v1.zip", "ca_east"),
}

CNEFE_BASE = "https://ftp.ibge.gov.br/Cadastro_Nacional_de_Enderecos_para_Fins_Estatisticos/Censo_Demografico_2022/Arquivos_CNEFE/CSV/UF"
CNEFE_SE_UFS = ["35_SP", "33_RJ", "31_MG", "32_ES"]
CNEFE_OTHER_UFS = [
    "11_RO", "12_AC", "13_AM", "14_RR", "15_PA", "16_AP", "17_TO",
    "21_MA", "22_PI", "23_CE", "24_RN", "25_PB", "26_PE", "27_AL", "28_SE", "29_BA",
    "41_PR", "42_SC", "43_RS", "50_MS", "51_MT", "52_GO", "53_DF",
]

OSM_EXTRA_PBF: dict[str, tuple[str, list[str]]] = {
    "south_korea": ("https://download.geofabrik.de/asia/south-korea-latest.osm.pbf", ["kr_kr"]),
    "ireland_ni": ("https://download.geofabrik.de/europe/ireland-and-northern-ireland-latest.osm.pbf", ["ie_ie", "gb_nir"]),
    "de_bw": ("https://download.geofabrik.de/europe/germany/baden-wuerttemberg-latest.osm.pbf", ["de_bw"]),
    "de_nw": ("https://download.geofabrik.de/europe/germany/nordrhein-westfalen-latest.osm.pbf", ["de_nw"]),
    "de_he": ("https://download.geofabrik.de/europe/germany/hessen-latest.osm.pbf", ["de_central"]),
    "de_ni": ("https://download.geofabrik.de/europe/germany/niedersachsen-latest.osm.pbf", ["de_north"]),
    "de_sn": ("https://download.geofabrik.de/europe/germany/sachsen-latest.osm.pbf", ["de_central"]),
    "great_britain": ("https://download.geofabrik.de/europe/great-britain-latest.osm.pbf", ["gb_lon", "gb_eng_n", "gb_eng_w", "gb_sct"]),
}

US_STATE_CODES = {
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "DC", "FL", "GA", "HI", "ID", "IL", "IN",
    "IA", "KS", "KY", "LA", "ME", "MD", "MA", "MI", "MN", "MS", "MO", "MT", "NE", "NV", "NH",
    "NJ", "NM", "NY", "NC", "ND", "OH", "OK", "OR", "PA", "PR", "RI", "SC", "SD", "TN", "TX",
    "UT", "VT", "VA", "WA", "WV", "WI", "WY",
}

AU_STATE_TO_SHARD = {
    "NSW": "au_nsw", "ACT": "au_nsw",
    "VIC": "au_vic", "TAS": "au_vic",
    "QLD": "au_qld",
    "WA": "au_west", "SA": "au_west", "NT": "au_west", "OT": "au_west",
}


def download_curl(url: str, dest: Path, min_bytes: int = 10_000, force: bool = False) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not force and dest.exists() and dest.stat().st_size >= min_bytes:
        print(f"[cache]    {dest.name} ({dest.stat().st_size / 1e6:.1f} MB)", flush=True)
        return dest
    tmp = dest.with_suffix(dest.suffix + ".part")
    t0 = time.perf_counter()
    print(f"[download] {dest.name} <- {url}", flush=True)
    subprocess.run(
        [
            "curl", "-fsSL", "--retry", "3", "--retry-delay", "2",
            "-C", "-", "-A", UA, "-o", str(tmp), url,
        ],
        check=True,
    )
    if tmp.stat().st_size < min_bytes:
        tmp.unlink(missing_ok=True)
        raise RuntimeError(f"Download too small for {url}")
    tmp.replace(dest)
    print(f"[ok]       {dest.name} ({dest.stat().st_size / 1e6:.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
    return dest


def load_shard_bboxes() -> dict[str, list[float]]:
    mf = json.loads(MANIFEST_PATH.read_text())
    return {s["id"]: s["bbox"] for s in mf["shards"]}


def make_duck(threads: int = 8) -> duckdb.DuckDBPyConnection:
    con = duckdb.connect()
    con.execute(f"SET threads={threads};")
    con.execute("SET preserve_insertion_order=false;")
    con.execute("SET memory_limit='24GB';")
    return con


def process_nad(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """USDOT National Address Database Release 24 -> per-state `extra_nad.csv`."""
    marker = reg_dir / ".nad_r24_done"
    if not force and marker.exists():
        print("[nad] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    zpath = download_curl(NAD_URL, reg_dir / "NAD_r24_TXT.zip", min_bytes=500_000_000, force=force)
    ext_dir = reg_dir / "nad_ext"
    ext_dir.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    txt_files = list(ext_dir.rglob("*.txt")) + list(ext_dir.rglob("*.csv"))
    if not txt_files:
        print("[nad] extracting NAD_r24_TXT.zip via unar (ZIP64/Deflate64) ...", flush=True)
        subprocess.run(
            ["unar", "-f", "-o", str(ext_dir), str(zpath), "TXT/NAD_r24.txt"],
            check=True,
        )
        txt_files = list(ext_dir.rglob("*.txt")) + list(ext_dir.rglob("*.csv"))
    txt = sorted(txt_files, key=lambda p: p.stat().st_size, reverse=True)[0]
    print(f"[nad] streaming {txt.name} ({txt.stat().st_size / 1e9:.2f} GB) via DuckDB ...", flush=True)

    con = make_duck(threads=10)
    # Collapse multi-unit rows to 1 clean rooftop per (state, zip, street, housenumber)
    # and bucket by US state in a single pass!
    pq_out = reg_dir / "nad_dedup.parquet"
    con.execute(f"""
        COPY (
            SELECT
                UPPER(TRIM(State)) AS st,
                ROUND(MEDIAN(TRY_CAST(Longitude AS DOUBLE)), 6) AS LON,
                ROUND(MEDIAN(TRY_CAST(Latitude AS DOUBLE)), 6) AS LAT,
                ANY_VALUE(TRIM(COALESCE(NULLIF(AddNo_Full, ''), Add_Number))) AS NUMBER,
                ANY_VALUE(TRIM(COALESCE(
                    NULLIF(StNam_Full, ''),
                    CONCAT_WS(' ', NULLIF(St_PreDir,''), NULLIF(St_PreTyp,''), NULLIF(St_Name,''), NULLIF(St_PosTyp,''), NULLIF(St_PosDir,''))
                ))) AS STREET,
                ANY_VALUE(TRIM(COALESCE(NULLIF(Post_City, ''), NULLIF(Inc_Muni, ''), ''))) AS CITY,
                ANY_VALUE(SUBSTR(TRIM(COALESCE(Zip_Code, '')), 1, 5)) AS POSTCODE
            FROM read_csv('{txt}', header=true, all_varchar=true, ignore_errors=true, quote='"')
            WHERE TRY_CAST(Latitude AS DOUBLE) BETWEEN 17.5 AND 72.0
              AND TRY_CAST(Longitude AS DOUBLE) BETWEEN -180.0 AND -64.0
              AND LENGTH(TRIM(COALESCE(NULLIF(AddNo_Full, ''), Add_Number, ''))) BETWEEN 1 AND 16
              AND LENGTH(TRIM(COALESCE(NULLIF(StNam_Full, ''), St_Name, ''))) >= 2
              AND UPPER(TRIM(COALESCE(State, ''))) IN ({",".join(f"'{s}'" for s in sorted(US_STATE_CODES))})
            GROUP BY
                UPPER(TRIM(State)),
                SUBSTR(TRIM(COALESCE(Zip_Code, '')), 1, 5),
                LOWER(TRIM(COALESCE(NULLIF(StNam_Full, ''), CONCAT_WS(' ', NULLIF(St_PreDir,''), NULLIF(St_PreTyp,''), NULLIF(St_Name,''), NULLIF(St_PosTyp,''), NULLIF(St_PosDir,''))))),
                LOWER(TRIM(COALESCE(NULLIF(AddNo_Full, ''), Add_Number)))
        ) TO '{pq_out}' (FORMAT PARQUET, COMPRESSION ZSTD);
    """)
    total_dedup = con.execute(f"SELECT COUNT(*) FROM read_parquet('{pq_out}')").fetchone()[0]
    print(f"[nad] deduplicated -> {total_dedup:,} unique US rooftops in {time.perf_counter()-t0:.1f}s", flush=True)

    touched: list[str] = []
    states = [r[0] for r in con.execute(f"SELECT DISTINCT st FROM read_parquet('{pq_out}') ORDER BY st").fetchall()]
    for st in states:
        sid = f"us_{st.lower()}"
        sdir = staging / sid
        if not sdir.exists():
            continue
        out_csv = sdir / "extra_nad.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        con.execute(f"""
            COPY (
                SELECT LON, LAT, NUMBER, STREET, CITY, POSTCODE
                FROM read_parquet('{pq_out}')
                WHERE st = '{st}'
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
        """)
        n = con.execute(f"SELECT COUNT(*) FROM read_parquet('{pq_out}') WHERE st = '{st}'").fetchone()[0]
        tmp.replace(out_csv)
        touched.append(sid)
        print(f"  [nad:{sid}] wrote {n:,} rooftops -> {out_csv.name}", flush=True)

    con.close()
    shutil.rmtree(ext_dir, ignore_errors=True)
    pq_out.unlink(missing_ok=True)
    if not keep_raw:
        zpath.unlink(missing_ok=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def process_statcan(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """Statistics Canada ODA v1 (9 provinces) -> per-shard `extra_statcan.csv`."""
    marker = reg_dir / ".statcan_done"
    if not force and marker.exists():
        print("[statcan] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    sc_dir = reg_dir / "statcan"
    sc_dir.mkdir(parents=True, exist_ok=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        futs = {
            ex.submit(download_curl, url, sc_dir / f"ODA_{prov}_v1.zip", 100_000, force): (prov, sid)
            for prov, (url, sid) in STATCAN_PROVS.items()
        }
        zips_by_shard: dict[str, list[Path]] = {}
        for fut in concurrent.futures.as_completed(futs):
            prov, sid = futs[fut]
            zp = fut.result()
            zips_by_shard.setdefault(sid, []).append(zp)

    con = make_duck(threads=8)
    touched: list[str] = []
    for sid, zps in sorted(zips_by_shard.items()):
        ext_csvs: list[Path] = []
        for zp in zps:
            with zipfile.ZipFile(zp) as zf:
                for m in zf.namelist():
                    if m.lower().startswith("oda_") and m.lower().endswith(".csv"):
                        dst = sc_dir / Path(m).name
                        with zf.open(m) as src, open(dst, "wb") as out:
                            shutil.copyfileobj(src, out, length=1 << 20)
                        ext_csvs.append(dst)
        if not ext_csvs:
            continue
        csv_list = "[" + ", ".join(f"'{p}'" for p in ext_csvs) + "]"
        out_csv = staging / sid / "extra_statcan.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        con.execute(f"""
            COPY (
                SELECT
                    ROUND(MEDIAN(TRY_CAST(longitude AS DOUBLE)), 6) AS LON,
                    ROUND(MEDIAN(TRY_CAST(latitude AS DOUBLE)), 6) AS LAT,
                    ANY_VALUE(TRIM(street_no)) AS NUMBER,
                    ANY_VALUE(TRIM(street)) AS STREET,
                    ANY_VALUE(TRIM(COALESCE(city, ''))) AS CITY,
                    ANY_VALUE(UPPER(REPLACE(TRIM(COALESCE(postal_code, '')), ' ', ''))) AS POSTCODE
                FROM read_csv({csv_list}, header=true, all_varchar=true, ignore_errors=true, union_by_name=true)
                WHERE TRY_CAST(latitude AS DOUBLE) BETWEEN 41.0 AND 84.0
                  AND TRY_CAST(longitude AS DOUBLE) BETWEEN -142.0 AND -52.0
                  AND LENGTH(TRIM(COALESCE(street_no, ''))) BETWEEN 1 AND 16
                  AND LENGTH(TRIM(COALESCE(street, ''))) >= 2
                GROUP BY
                    UPPER(REPLACE(TRIM(COALESCE(postal_code, '')), ' ', '')),
                    LOWER(TRIM(street)),
                    LOWER(TRIM(street_no))
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
        """)
        n = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(out_csv)
        touched.append(sid)
        print(f"  [statcan:{sid}] wrote {n:,} rooftops -> {out_csv.name}", flush=True)
        for p in ext_csvs:
            p.unlink(missing_ok=True)
    con.close()
    if not keep_raw:
        shutil.rmtree(sc_dir, ignore_errors=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def process_uk_ppd(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """UK HM Land Registry Price Paid Data joined with cached OS Code-Point Open (15m centroids)."""
    marker = reg_dir / ".uk_ppd_done"
    if not force and marker.exists():
        print("[uk_ppd] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    uk_cp_dir = staging / "_uk_codepoint_csv"
    if not uk_cp_dir.exists() or not any(uk_cp_dir.glob("*.csv")):
        raise RuntimeError(f"Missing cached OS Code-Point Open CSVs at {uk_cp_dir}")

    ppd_csv = download_curl(UK_PPD_URL, reg_dir / "uk_pp_complete.csv", min_bytes=500_000_000, force=force)
    t0 = time.perf_counter()
    con = make_duck(threads=10)
    con.execute("INSTALL spatial; LOAD spatial;")

    # Build in-memory 1.75M UK postcode -> WGS84 (lat, lon) table from OS Code-Point Open
    print("[uk_ppd] joining 29M Land Registry PPD rows with 1.75M OS Code-Point Open centroids ...", flush=True)
    pq_out = reg_dir / "uk_ppd_geocoded.parquet"
    con.execute(f"""
        COPY (
            WITH cp AS (
                SELECT
                    UPPER(REPLACE(TRIM(column0), ' ', '')) AS pc_compact,
                    TRIM(REGEXP_REPLACE(column0, '\\s+', ' ')) AS postcode,
                    ROUND(ST_Y(geom), 6) AS lat,
                    ROUND(ST_X(geom), 6) AS lon
                FROM (
                    SELECT
                        column0,
                        ST_Transform(
                            ST_Point(TRY_CAST(column2 AS DOUBLE), TRY_CAST(column3 AS DOUBLE)),
                            'EPSG:27700', 'EPSG:4326', true
                        ) AS geom
                    FROM read_csv('{uk_cp_dir}/*.csv', header=false, all_varchar=true, ignore_errors=true)
                    WHERE TRY_CAST(column2 AS DOUBLE) IS NOT NULL AND TRY_CAST(column3 AS DOUBLE) IS NOT NULL
                )
                WHERE ST_Y(geom) BETWEEN 49.0 AND 61.5 AND ST_X(geom) BETWEEN -9.0 AND 2.5
            ),
            ppd AS (
                SELECT
                    UPPER(REPLACE(TRIM(column03), ' ', '')) AS pc_compact,
                    ANY_VALUE(TRIM(column07)) AS paon,
                    ANY_VALUE(TRIM(column09)) AS street,
                    ANY_VALUE(TRIM(COALESCE(NULLIF(column11, ''), column12, ''))) AS city
                FROM read_csv('{ppd_csv}', header=false, all_varchar=true, ignore_errors=true, quote='"')
                WHERE LENGTH(TRIM(COALESCE(column03, ''))) >= 5
                  AND LENGTH(TRIM(COALESCE(column07, ''))) BETWEEN 1 AND 16
                  AND LENGTH(TRIM(COALESCE(column09, ''))) >= 2
                  AND REGEXP_MATCHES(TRIM(column07), '^[0-9]+[A-Za-z]?(-[0-9]+[A-Za-z]?)?$')
                GROUP BY
                    UPPER(REPLACE(TRIM(column03), ' ', '')),
                    LOWER(TRIM(column09)),
                    LOWER(TRIM(column07))
            )
            SELECT
                cp.lon AS LON,
                cp.lat AS LAT,
                ppd.paon AS NUMBER,
                ppd.street AS STREET,
                ppd.city AS CITY,
                cp.postcode AS POSTCODE
            FROM ppd
            JOIN cp ON ppd.pc_compact = cp.pc_compact
        ) TO '{pq_out}' (FORMAT PARQUET, COMPRESSION ZSTD);
    """)
    total = con.execute(f"SELECT COUNT(*) FROM read_parquet('{pq_out}')").fetchone()[0]
    print(f"[uk_ppd] geocoded {total:,} unique UK street-number rooftops in {time.perf_counter()-t0:.1f}s", flush=True)

    bboxes = load_shard_bboxes()
    touched: list[str] = []
    for sid in ["gb_lon", "gb_eng_n", "gb_eng_w", "gb_sct"]:
        min_lat, min_lon, max_lat, max_lon = bboxes[sid]
        out_csv = staging / sid / "extra_uk_ppd.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        con.execute(f"""
            COPY (
                SELECT LON, LAT, NUMBER, STREET, CITY, POSTCODE
                FROM read_parquet('{pq_out}')
                WHERE LAT BETWEEN {min_lat} AND {max_lat}
                  AND LON BETWEEN {min_lon} AND {max_lon}
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
        """)
        n = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(out_csv)
        touched.append(sid)
        print(f"  [uk_ppd:{sid}] wrote {n:,} rooftops -> {out_csv.name}", flush=True)

    con.close()
    pq_out.unlink(missing_ok=True)
    if not keep_raw:
        ppd_csv.unlink(missing_ok=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def process_gnaf(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """Australia Geoscape G-NAF Nov 2026 -> `au_nsw`, `au_vic`, `au_qld`, `au_west` (`extra_gnaf.csv`)."""
    marker = reg_dir / ".gnaf_done"
    if not force and marker.exists():
        print("[gnaf] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    zpath = download_curl(GNAF_URL, reg_dir / "gnaf_nov26_gda2020.zip", min_bytes=500_000_000, force=force)
    ext_dir = reg_dir / "gnaf_ext"
    ext_dir.mkdir(parents=True, exist_ok=True)
    t0 = time.perf_counter()
    needed_suffixes = (
        "_ADDRESS_DETAIL_psv.psv",
        "_ADDRESS_DEFAULT_GEOCODE_psv.psv",
        "_STREET_LOCALITY_psv.psv",
        "_LOCALITY_psv.psv",
        "Authority_Code_STREET_TYPE_AUT_psv.psv",
    )
    print("[gnaf] extracting core PSV tables ...", flush=True)
    with zipfile.ZipFile(zpath) as zf:
        for m in zf.namelist():
            if m.endswith(needed_suffixes):
                dst = ext_dir / Path(m).name
                if not dst.exists():
                    with zf.open(m) as src, open(dst, "wb") as out:
                        shutil.copyfileobj(src, out, length=1 << 20)

    con = make_duck(threads=10)
    st_type_file = next(ext_dir.glob("*STREET_TYPE_AUT_psv.psv"))
    con.execute(f"""
        CREATE TEMP TABLE st_types AS
        SELECT CODE, NAME
        FROM read_csv('{st_type_file}', delim='|', header=true, all_varchar=true);
    """)

    shard_sql_parts: dict[str, list[str]] = {}
    for st_code, sid in AU_STATE_TO_SHARD.items():
        ad_f = ext_dir / f"{st_code}_ADDRESS_DETAIL_psv.psv"
        geo_f = ext_dir / f"{st_code}_ADDRESS_DEFAULT_GEOCODE_psv.psv"
        str_f = ext_dir / f"{st_code}_STREET_LOCALITY_psv.psv"
        loc_f = ext_dir / f"{st_code}_LOCALITY_psv.psv"
        if not (ad_f.exists() and geo_f.exists() and str_f.exists() and loc_f.exists()):
            continue
        shard_sql_parts.setdefault(sid, []).append(f"""
            SELECT
                ROUND(TRY_CAST(g.LONGITUDE AS DOUBLE), 6) AS LON,
                ROUND(TRY_CAST(g.LATITUDE AS DOUBLE), 6) AS LAT,
                CASE
                    WHEN COALESCE(a.NUMBER_LAST, '') != '' AND a.NUMBER_LAST != a.NUMBER_FIRST THEN
                        CONCAT(a.NUMBER_FIRST, COALESCE(a.NUMBER_FIRST_SUFFIX, ''), '-', a.NUMBER_LAST, COALESCE(a.NUMBER_LAST_SUFFIX, ''))
                    ELSE
                        CONCAT(a.NUMBER_FIRST, COALESCE(a.NUMBER_FIRST_SUFFIX, ''))
                END AS NUMBER,
                TRIM(CONCAT_WS(' ', s.STREET_NAME, COALESCE(st.NAME, s.STREET_TYPE_CODE, ''), NULLIF(s.STREET_SUFFIX_CODE, ''))) AS STREET,
                TRIM(COALESCE(l.LOCALITY_NAME, '')) AS CITY,
                TRIM(COALESCE(a.POSTCODE, '')) AS POSTCODE
            FROM read_csv('{ad_f}', delim='|', header=true, all_varchar=true, ignore_errors=true) a
            JOIN read_csv('{geo_f}', delim='|', header=true, all_varchar=true, ignore_errors=true) g
              ON a.ADDRESS_DETAIL_PID = g.ADDRESS_DETAIL_PID
            JOIN read_csv('{str_f}', delim='|', header=true, all_varchar=true, ignore_errors=true) s
              ON a.STREET_LOCALITY_PID = s.STREET_LOCALITY_PID
            LEFT JOIN read_csv('{loc_f}', delim='|', header=true, all_varchar=true, ignore_errors=true) l
              ON a.LOCALITY_PID = l.LOCALITY_PID
            LEFT JOIN st_types st ON s.STREET_TYPE_CODE = st.CODE
            WHERE a.DATE_RETIRED IS NULL
              AND g.DATE_RETIRED IS NULL
              AND COALESCE(a.NUMBER_FIRST, '') != ''
              AND TRY_CAST(g.LATITUDE AS DOUBLE) BETWEEN -45.0 AND -9.0
              AND TRY_CAST(g.LONGITUDE AS DOUBLE) BETWEEN 110.0 AND 160.0
        """)

    touched: list[str] = []
    for sid, parts in sorted(shard_sql_parts.items()):
        out_csv = staging / sid / "extra_gnaf.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        union = " UNION ALL ".join(parts)
        con.execute(f"""
            COPY (
                SELECT
                    ROUND(MEDIAN(LON), 6) AS LON,
                    ROUND(MEDIAN(LAT), 6) AS LAT,
                    ANY_VALUE(NUMBER) AS NUMBER,
                    ANY_VALUE(STREET) AS STREET,
                    ANY_VALUE(CITY) AS CITY,
                    ANY_VALUE(POSTCODE) AS POSTCODE
                FROM ({union})
                WHERE LENGTH(STREET) >= 2 AND LENGTH(NUMBER) BETWEEN 1 AND 20
                GROUP BY POSTCODE, LOWER(STREET), LOWER(NUMBER)
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
        """)
        n = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(out_csv)
        touched.append(sid)
        print(f"  [gnaf:{sid}] wrote {n:,} rooftops -> {out_csv.name}", flush=True)

    con.close()
    shutil.rmtree(ext_dir, ignore_errors=True)
    if not keep_raw:
        zpath.unlink(missing_ok=True)
    print(f"[gnaf] finished in {time.perf_counter()-t0:.1f}s", flush=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def process_cnefe(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """Brazil IBGE CNEFE 2022 (all 27 UFs) -> missing rooftops (`extra_cnefe.csv`) + 8-digit CEPs!"""
    marker = reg_dir / ".cnefe_done"
    if not force and marker.exists():
        print("[cnefe] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    cdir = reg_dir / "cnefe"
    cdir.mkdir(parents=True, exist_ok=True)
    all_ufs = CNEFE_SE_UFS + CNEFE_OTHER_UFS
    t0 = time.perf_counter()

    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as ex:
        futs = {
            ex.submit(download_curl, f"{CNEFE_BASE}/{uf}.zip", cdir / f"{uf}.zip", 100_000, force): uf
            for uf in all_ufs
        }
        for fut in concurrent.futures.as_completed(futs):
            fut.result()

    con = make_duck(threads=10)
    touched: list[str] = []

    for sid, ufs in [("br_se", CNEFE_SE_UFS), ("br_other", CNEFE_OTHER_UFS)]:
        state_pqs: list[Path] = []
        cep_pqs: list[Path] = []
        for uf in ufs:
            zp = cdir / f"{uf}.zip"
            ext = cdir / f"ext_{uf}"
            ext.mkdir(exist_ok=True)
            with zipfile.ZipFile(zp) as zf:
                for m in zf.namelist():
                    if m.lower().endswith(".csv"):
                        zf.extract(m, ext)
            csv_f = next(ext.rglob("*.csv"))
            spq = cdir / f"{uf}_addrs.parquet"
            cpq = cdir / f"{uf}_ceps.parquet"
            # Collapse apartment units into 1 building rooftop per (CEP, street, number)
            con.execute(f"""
                COPY (
                    SELECT
                        ROUND(MEDIAN(TRY_CAST(LONGITUDE AS DOUBLE)), 6) AS LON,
                        ROUND(MEDIAN(TRY_CAST(LATITUDE AS DOUBLE)), 6) AS LAT,
                        ANY_VALUE(TRIM(NUM_ENDERECO)) AS NUMBER,
                        ANY_VALUE(TRIM(CONCAT_WS(' ',
                            NULLIF(TRIM(NOM_TIPO_SEGLOGR), ''),
                            NULLIF(TRIM(NOM_TITULO_SEGLOGR), ''),
                            NULLIF(TRIM(NOM_SEGLOGR), '')
                        ))) AS STREET,
                        ANY_VALUE(TRIM(COALESCE(DSC_LOCALIDADE, ''))) AS CITY,
                        SUBSTR(LPAD(TRIM(CEP), 8, '0'), 1, 5) || '-' || SUBSTR(LPAD(TRIM(CEP), 8, '0'), 6, 3) AS POSTCODE
                    FROM read_csv('{csv_f}', delim=';', header=true, all_varchar=true, ignore_errors=true, quote='')
                    WHERE TRY_CAST(LATITUDE AS DOUBLE) BETWEEN -35.0 AND 6.0
                      AND TRY_CAST(LONGITUDE AS DOUBLE) BETWEEN -75.0 AND -32.0
                      AND LENGTH(TRIM(COALESCE(NOM_SEGLOGR, ''))) >= 2
                      AND UPPER(TRIM(COALESCE(NOM_SEGLOGR, ''))) NOT IN ('SEM DENOMINACAO', 'S/N', 'SEM NOME')
                      AND TRIM(COALESCE(NUM_ENDERECO, '')) NOT IN ('', '0', 'SN', 'S/N')
                      AND LENGTH(TRIM(COALESCE(NUM_ENDERECO, ''))) <= 12
                      AND LENGTH(TRIM(COALESCE(CEP, ''))) = 8
                    GROUP BY
                        TRIM(CEP),
                        LOWER(TRIM(CONCAT_WS(' ', NULLIF(TRIM(NOM_TIPO_SEGLOGR), ''), NULLIF(TRIM(NOM_TITULO_SEGLOGR), ''), NULLIF(TRIM(NOM_SEGLOGR), '')))),
                        LOWER(TRIM(NUM_ENDERECO))
                ) TO '{spq}' (FORMAT PARQUET, COMPRESSION ZSTD);
            """)
            con.execute(f"""
                COPY (
                    SELECT
                        SUBSTR(LPAD(TRIM(CEP), 8, '0'), 1, 5) || '-' || SUBSTR(LPAD(TRIM(CEP), 8, '0'), 6, 3) AS postcode,
                        ANY_VALUE(TRIM(COALESCE(DSC_LOCALIDADE, ''))) AS city,
                        'BR' AS country,
                        ROUND(MEDIAN(TRY_CAST(LATITUDE AS DOUBLE)), 6) AS lat,
                        ROUND(MEDIAN(TRY_CAST(LONGITUDE AS DOUBLE)), 6) AS lon,
                        ROUND(MIN(TRY_CAST(LATITUDE AS DOUBLE)), 6) AS min_lat,
                        ROUND(MIN(TRY_CAST(LONGITUDE AS DOUBLE)), 6) AS min_lon,
                        ROUND(MAX(TRY_CAST(LATITUDE AS DOUBLE)), 6) AS max_lat,
                        ROUND(MAX(TRY_CAST(LONGITUDE AS DOUBLE)), 6) AS max_lon,
                        COUNT(*) AS count
                    FROM read_csv('{csv_f}', delim=';', header=true, all_varchar=true, ignore_errors=true, quote='')
                    WHERE TRY_CAST(LATITUDE AS DOUBLE) BETWEEN -35.0 AND 6.0
                      AND TRY_CAST(LONGITUDE AS DOUBLE) BETWEEN -75.0 AND -32.0
                      AND LENGTH(TRIM(COALESCE(CEP, ''))) = 8
                    GROUP BY TRIM(CEP)
                ) TO '{cpq}' (FORMAT PARQUET, COMPRESSION ZSTD);
            """)
            state_pqs.append(spq)
            cep_pqs.append(cpq)
            shutil.rmtree(ext, ignore_errors=True)
            if not keep_raw:
                zp.unlink(missing_ok=True)
            print(f"  [cnefe:{uf}] staged rooftops + CEPs", flush=True)

        # Anti-join against existing staging/<sid>/addresses.csv so we ONLY add genuinely missing rooftops
        # (critical for keeping br_se.txg safely under Cloudflare's 512 MB Edge cache limit!)
        pq_list = "[" + ", ".join(f"'{p}'" for p in state_pqs) + "]"
        base_csv = staging / sid / "addresses.csv"
        out_csv = staging / sid / "extra_cnefe.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        if base_csv.exists() and base_csv.stat().st_size > 1000:
            con.execute(f"""
                COPY (
                    WITH existing AS (
                        SELECT DISTINCT
                            LOWER(TRIM(STREET)) AS st_k,
                            LOWER(TRIM(NUMBER)) AS hn_k,
                            REPLACE(TRIM(COALESCE(POSTCODE, '')), '-', '') AS pc_k
                        FROM read_csv('{base_csv}', header=true, all_varchar=true, ignore_errors=true)
                    )
                    SELECT c.LON, c.LAT, c.NUMBER, c.STREET, c.CITY, c.POSTCODE
                    FROM read_parquet({pq_list}) c
                    LEFT JOIN existing e
                      ON LOWER(c.STREET) = e.st_k
                     AND LOWER(c.NUMBER) = e.hn_k
                     AND REPLACE(c.POSTCODE, '-', '') = e.pc_k
                    WHERE e.st_k IS NULL
                ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
            """)
        else:
            con.execute(f"""
                COPY (
                    SELECT LON, LAT, NUMBER, STREET, CITY, POSTCODE
                    FROM read_parquet({pq_list})
                ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
            """)
        n_add = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(out_csv)

        # Merge authoritative 8-digit Brazilian CEPs into staging/<sid>/postcodes.tsv
        cep_list = "[" + ", ".join(f"'{p}'" for p in cep_pqs) + "]"
        pc_tsv = staging / sid / "postcodes.tsv"
        pc_tmp = pc_tsv.with_suffix(".tmp.tsv")
        if pc_tsv.exists() and pc_tsv.stat().st_size > 64:
            con.execute(f"""
                COPY (
                    WITH old_pc AS (
                        SELECT postcode, city, country, TRY_CAST(lat AS DOUBLE) AS lat, TRY_CAST(lon AS DOUBLE) AS lon,
                               TRY_CAST(min_lat AS DOUBLE) AS min_lat, TRY_CAST(min_lon AS DOUBLE) AS min_lon,
                               TRY_CAST(max_lat AS DOUBLE) AS max_lat, TRY_CAST(max_lon AS DOUBLE) AS max_lon,
                               TRY_CAST(count AS BIGINT) AS count
                        FROM read_csv('{pc_tsv}', delim='\t', header=true, quote='', escape='', all_varchar=true, ignore_errors=true)
                    ),
                    new_pc AS (
                        SELECT postcode, city, country, lat, lon, min_lat, min_lon, max_lat, max_lon, count
                        FROM read_parquet({cep_list})
                    ),
                    merged AS (
                        SELECT * FROM new_pc
                        UNION ALL
                        SELECT o.* FROM old_pc o
                        LEFT JOIN new_pc n ON REPLACE(o.postcode, '-', '') = REPLACE(n.postcode, '-', '')
                        WHERE n.postcode IS NULL
                    )
                    SELECT * FROM merged
                ) TO '{pc_tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """)
        else:
            con.execute(f"COPY (SELECT * FROM read_parquet({cep_list})) TO '{pc_tmp}' (HEADER, DELIMITER '\t', QUOTE '');")
        n_pc = sum(1 for _ in open(pc_tmp, "rb")) - 1
        pc_tmp.replace(pc_tsv)
        touched.append(sid)
        print(f"  [cnefe:{sid}] +{n_add:,} missing rooftops | {n_pc:,} total CEPs in postcodes.tsv", flush=True)
        for p in state_pqs + cep_pqs:
            p.unlink(missing_ok=True)

    con.close()
    shutil.rmtree(cdir, ignore_errors=True)
    print(f"[cnefe] finished in {time.perf_counter()-t0:.1f}s", flush=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def process_osm_extra(staging: Path, reg_dir: Path, force: bool, keep_raw: bool) -> list[str]:
    """Geofabrik OSM PBFs for DE (BW/NW/HE/NI/SN), GB, IE+NI, and South Korea -> `extra_osm.csv` + NI/IE postcodes."""
    marker = reg_dir / ".osm_extra_done"
    if not force and marker.exists():
        print("[osm_extra] already converted (use --force to rerun)", flush=True)
        return sorted(json.loads(marker.read_text()))

    odir = reg_dir / "osm_extra"
    odir.mkdir(parents=True, exist_ok=True)
    bboxes = load_shard_bboxes()

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
        futs = {
            ex.submit(download_curl, url, odir / f"{key}.osm.pbf", 500_000, force): (key, sids)
            for key, (url, sids) in OSM_EXTRA_PBF.items()
        }
        pbfs: dict[str, tuple[Path, list[str]]] = {}
        for fut in concurrent.futures.as_completed(futs):
            key, sids = futs[fut]
            pbfs[key] = (fut.result(), sids)

    # Extract addresses using our fast pure-Rust `texspace extract-osm-addresses` (2 workers)
    extracted: dict[str, tuple[Path, list[str]]] = {}
    def run_extract(key: str, pbf: Path) -> tuple[str, Path]:
        csv_p = odir / f"{key}_osm.csv"
        if not force and csv_p.exists() and csv_p.stat().st_size > 1000:
            return key, csv_p
        t0 = time.perf_counter()
        subprocess.run(
            [str(TEXSPACE_BIN), "extract-osm-addresses", "--osm", str(pbf), "-o", str(csv_p)],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        print(f"  [osm_extra:extract:{key}] {csv_p.stat().st_size/1e6:.1f} MB in {time.perf_counter()-t0:.1f}s", flush=True)
        return key, csv_p

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as ex:
        futs = [ex.submit(run_extract, k, pbf) for k, (pbf, _) in pbfs.items()]
        for fut in concurrent.futures.as_completed(futs):
            k, csv_p = fut.result()
            extracted[k] = (csv_p, pbfs[k][1])

    # Group extracted CSVs by target shard and clip cleanly by shard bbox
    shard_csvs: dict[str, list[Path]] = {}
    for _, (csv_p, sids) in extracted.items():
        for sid in sids:
            shard_csvs.setdefault(sid, []).append(csv_p)

    con = make_duck(threads=8)
    touched: list[str] = []
    for sid, csvs in sorted(shard_csvs.items()):
        min_lat, min_lon, max_lat, max_lon = bboxes[sid]
        clist = "[" + ", ".join(f"'{p}'" for p in csvs) + "]"
        out_csv = staging / sid / "extra_osm.csv"
        tmp = out_csv.with_suffix(".tmp.csv")
        con.execute(f"""
            COPY (
                SELECT
                    ROUND(MEDIAN(TRY_CAST(LON AS DOUBLE)), 6) AS LON,
                    ROUND(MEDIAN(TRY_CAST(LAT AS DOUBLE)), 6) AS LAT,
                    ANY_VALUE(TRIM(NUMBER)) AS NUMBER,
                    ANY_VALUE(TRIM(STREET)) AS STREET,
                    ANY_VALUE(TRIM(COALESCE(CITY, ''))) AS CITY,
                    ANY_VALUE(TRIM(COALESCE(POSTCODE, ''))) AS POSTCODE
                FROM read_csv({clist}, header=true, all_varchar=true, ignore_errors=true)
                WHERE TRY_CAST(LAT AS DOUBLE) BETWEEN {min_lat} AND {max_lat}
                  AND TRY_CAST(LON AS DOUBLE) BETWEEN {min_lon} AND {max_lon}
                  AND LENGTH(TRIM(COALESCE(NUMBER, ''))) BETWEEN 1 AND 16
                  AND LENGTH(TRIM(COALESCE(STREET, ''))) >= 2
                GROUP BY TRIM(COALESCE(POSTCODE, '')), LOWER(TRIM(STREET)), LOWER(TRIM(NUMBER))
            ) TO '{tmp}' (HEADER, DELIMITER ',', QUOTE '"');
        """)
        n = sum(1 for _ in open(tmp, "rb")) - 1
        tmp.replace(out_csv)
        touched.append(sid)
        print(f"  [osm_extra:{sid}] wrote {n:,} rooftops -> {out_csv.name}", flush=True)

        # Bonus: extract ODbL postcodes into postcodes.tsv for gb_nir (BT*) and ie_ie (Eircode)!
        if sid in ("gb_nir", "ie_ie"):
            cc = "GB" if sid == "gb_nir" else "IE"
            pc_tsv = staging / sid / "postcodes.tsv"
            pc_tmp = pc_tsv.with_suffix(".tmp.tsv")
            con.execute(f"""
                COPY (
                    WITH osm_pc AS (
                        SELECT
                            UPPER(TRIM(POSTCODE)) AS postcode,
                            ANY_VALUE(TRIM(COALESCE(CITY, ''))) AS city,
                            '{cc}' AS country,
                            ROUND(MEDIAN(TRY_CAST(LAT AS DOUBLE)), 6) AS lat,
                            ROUND(MEDIAN(TRY_CAST(LON AS DOUBLE)), 6) AS lon,
                            ROUND(MIN(TRY_CAST(LAT AS DOUBLE)), 6) AS min_lat,
                            ROUND(MIN(TRY_CAST(LON AS DOUBLE)), 6) AS min_lon,
                            ROUND(MAX(TRY_CAST(LAT AS DOUBLE)), 6) AS max_lat,
                            ROUND(MAX(TRY_CAST(LON AS DOUBLE)), 6) AS max_lon,
                            COUNT(*) AS count
                        FROM read_csv({clist}, header=true, all_varchar=true, ignore_errors=true)
                        WHERE TRY_CAST(LAT AS DOUBLE) BETWEEN {min_lat} AND {max_lat}
                          AND TRY_CAST(LON AS DOUBLE) BETWEEN {min_lon} AND {max_lon}
                          AND LENGTH(TRIM(COALESCE(POSTCODE, ''))) BETWEEN 5 AND 10
                        GROUP BY UPPER(TRIM(POSTCODE))
                    ),
                    old_pc AS (
                        SELECT postcode, city, country, TRY_CAST(lat AS DOUBLE) AS lat, TRY_CAST(lon AS DOUBLE) AS lon,
                               TRY_CAST(min_lat AS DOUBLE) AS min_lat, TRY_CAST(min_lon AS DOUBLE) AS min_lon,
                               TRY_CAST(max_lat AS DOUBLE) AS max_lat, TRY_CAST(max_lon AS DOUBLE) AS max_lon,
                               TRY_CAST(count AS BIGINT) AS count
                        FROM read_csv('{pc_tsv}', delim='\t', header=true, quote='', escape='', all_varchar=true, ignore_errors=true)
                    )
                    SELECT * FROM old_pc
                    UNION ALL
                    SELECT n.* FROM osm_pc n
                    LEFT JOIN old_pc o ON REPLACE(UPPER(o.postcode), ' ', '') = REPLACE(UPPER(n.postcode), ' ', '')
                    WHERE o.postcode IS NULL
                ) TO '{pc_tmp}' (HEADER, DELIMITER '\t', QUOTE '');
            """)
            n_pc = sum(1 for _ in open(pc_tmp, "rb")) - 1
            pc_tmp.replace(pc_tsv)
            print(f"  [osm_extra:{sid}] enriched postcodes.tsv -> {n_pc:,} postcodes", flush=True)

    con.close()
    if not keep_raw:
        shutil.rmtree(odir, ignore_errors=True)
    marker.write_text(json.dumps(sorted(touched)))
    return touched


def main() -> None:
    ap = argparse.ArgumentParser(description="Enrich texspace shards from open government address registries")
    ap.add_argument(
        "--sources",
        default="nad,statcan,uk_ppd,gnaf,cnefe,osm_extra",
        help="Comma-separated sources: nad,statcan,uk_ppd,gnaf,cnefe,osm_extra",
    )
    ap.add_argument("--out", type=Path, default=ROOT / "data/global")
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--keep-raw", action="store_true", help="Keep raw downloaded zip/pbf archives")
    args = ap.parse_args()

    staging = args.out / "staging"
    reg_dir = staging / "_registries"
    reg_dir.mkdir(parents=True, exist_ok=True)

    handlers = {
        "nad": process_nad,
        "statcan": process_statcan,
        "uk_ppd": process_uk_ppd,
        "gnaf": process_gnaf,
        "cnefe": process_cnefe,
        "osm_extra": process_osm_extra,
    }
    sources = [s.strip().lower() for s in args.sources.split(",") if s.strip()]
    for s in sources:
        if s not in handlers:
            raise SystemExit(f"Unknown source {s!r}; valid: {', '.join(handlers)}")

    all_touched: set[str] = set()
    for s in sources:
        t0 = time.perf_counter()
        print(f"\n=== SOURCE: {s} ===", flush=True)
        touched = handlers[s](staging, reg_dir, args.force, args.keep_raw)
        all_touched.update(touched)
        print(f"=== DONE {s}: {len(touched)} shards in {time.perf_counter()-t0:.1f}s ===", flush=True)

    print(f"\nALL SOURCES DONE. Touched {len(all_touched)} unique shards:", ",".join(sorted(all_touched)), flush=True)


if __name__ == "__main__":
    main()
