#!/usr/bin/env python3
"""Download, normalize, deduplicate, and stage additional EU + JP + NZ open government address
& postcode registries into per-shard `data/global/staging/<shard>/extra_<source>.csv` and
merge missing postal codes into `postcodes.tsv`.

Supported `--sources` (all open government / CC0 / CC-BY / Etalab / ODbL):
  - `fr_ban`   : France Base Adresse Nationale (Etalab Licence Ouverte, ~26M official rooftops + 5-digit postcodes)
  - `ch_gwr`   : Switzerland swisstopo Official Directory of Building Addresses (OGD, ~3.2M rooftops + 4-digit postcodes)
  - `de_extra` : Remaining Germany OSM PBFs (`berlin`, `bayern` -> `de_be`, `de_by`, completing DE alongside enrich_open_registries.py)
  - `nz_osm`   : New Zealand Geofabrik OSM PBF (`nz_nz`)
  - `es_osm`   : Spain Geofabrik OSM PBF (`es_pt`)
  - `jp_osm`   : Japan Geofabrik OSM PBF (`jp_kanto`, `jp_kansai`, `jp_chubu`, `jp_west`, `jp_north`) + Japan Post `utf_ken_all.zip`
  - `postcodes`: Zero-download sweep deriving missing postal code centroids from ALL staged `extra_*.csv`
                 (FR BAN, CH GWR, BR CNEFE 8-digit CEPs, US NAD, UK PPD, AU G-NAF, CA StatCan, JP/DE/ES/NZ) into `postcodes.tsv`!

Every downloaded archive is deleted immediately after staging compact per-shard CSVs so disk usage stays bounded.
"""

from __future__ import annotations

import argparse
import csv
import gzip
import json
import os
import shutil
import subprocess
import time
import urllib.request
import zipfile
from collections import defaultdict
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
STAGING = ROOT / "data" / "global" / "staging"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
UA = "Mozilla/5.0 (compatible; texspace-intl-registries/1.0; +https://texspace.dev)"

FR_BAN_URL = "https://adresse.data.gouv.fr/data/ban/adresses/latest/csv/adresses-france.csv.gz"
CH_STAC_URL = "https://data.geo.admin.ch/api/stac/v1/collections/ch.swisstopo.amtliches-gebaeudeadressverzeichnis/items"
JP_POST_URL = "https://www.post.japanpost.jp/service/search/zipcode/download/utf/zip/utf_ken_all.zip"

OSM_INTL: dict[str, tuple[str, list[str]]] = {
    "de_be": ("https://download.geofabrik.de/europe/germany/berlin-latest.osm.pbf", ["de_be"]),
    "de_by": ("https://download.geofabrik.de/europe/germany/bayern-latest.osm.pbf", ["de_by"]),
    "nz_nz": ("https://download.geofabrik.de/australia-oceania/new-zealand-latest.osm.pbf", ["nz_nz"]),
    "es_pt": ("https://download.geofabrik.de/europe/spain-latest.osm.pbf", ["es_pt"]),
    "jp_all": (
        "https://download.geofabrik.de/asia/japan-latest.osm.pbf",
        ["jp_kanto", "jp_kansai", "jp_chubu", "jp_west", "jp_north"],
    ),
}

FR_SHARDS = ["fr_idf", "fr_north", "fr_west", "fr_center", "fr_east", "fr_south"]


def download_curl(url: str, dest: Path, min_bytes: int = 10_000, force: bool = False) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and dest.stat().st_size >= min_bytes and not force:
        print(f"  [cache] {dest.name} ({dest.stat().st_size/(1024*1024):.1f} MB)", flush=True)
        return dest
    tmp = dest.with_suffix(dest.suffix + ".part")
    t0 = time.perf_counter()
    print(f"  [dl] {url} -> {dest.name} ...", flush=True)
    subprocess.run(
        [
            "curl", "-fSL", "--retry", "4", "--retry-delay", "3",
            "--connect-timeout", "30", "-A", UA, "-o", str(tmp), url,
        ],
        check=True,
    )
    if tmp.stat().st_size < min_bytes:
        tmp.unlink(missing_ok=True)
        raise RuntimeError(f"Download too small for {url}")
    tmp.replace(dest)
    print(f"  [dl] done {dest.name} ({dest.stat().st_size/(1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
    return dest


def load_manifest() -> dict[str, dict]:
    m = json.loads(MANIFEST_PATH.read_text())
    return {s["id"]: s for s in m["shards"]}


def stage_fr_ban(shards_by_id: dict[str, dict], tmp_root: Path, force: bool = False) -> list[str]:
    """Download official French BAN (~26M rooftops) and route into the 6 French shards via DuckDB."""
    marker = tmp_root / ".fr_ban.done"
    if marker.exists() and not force:
        print("[fr_ban] already staged (use --force to re-stage)", flush=True)
        return FR_SHARDS
    t0 = time.perf_counter()
    gz_path = download_curl(FR_BAN_URL, tmp_root / "adresses-france.csv.gz", min_bytes=200_000_000, force=force)
    con = duckdb.connect()
    con.execute("SET threads=10;")
    print("[fr_ban] slicing official French BAN rooftops into 6 fr_* shards ...", flush=True)
    touched: list[str] = []
    for sid in FR_SHARDS:
        min_lat, min_lon, max_lat, max_lon = shards_by_id[sid]["bbox"]
        out_csv = STAGING / sid / "extra_ban.csv"
        tmp_csv = out_csv.with_suffix(".tmp.csv")
        con.execute(
            f"""
            COPY (
                SELECT
                    ROUND(CAST(lon AS DOUBLE), 6) AS LON,
                    ROUND(CAST(lat AS DOUBLE), 6) AS LAT,
                    TRIM(CONCAT(COALESCE(numero, ''), CASE WHEN COALESCE(rep, '') != '' THEN CONCAT(' ', TRIM(rep)) ELSE '' END)) AS NUMBER,
                    TRIM(COALESCE(nom_voie, '')) AS STREET,
                    TRIM(COALESCE(nom_commune, '')) AS CITY,
                    TRIM(COALESCE(code_postal, '')) AS POSTCODE
                FROM read_csv('{gz_path}', delim=';', header=true, all_varchar=true, ignore_errors=true)
                WHERE TRY_CAST(lat AS DOUBLE) BETWEEN {min_lat} AND {max_lat}
                  AND TRY_CAST(lon AS DOUBLE) BETWEEN {min_lon} AND {max_lon}
                  AND TRIM(COALESCE(numero, '')) != ''
                  AND TRIM(COALESCE(nom_voie, '')) != ''
            ) TO '{tmp_csv}' (HEADER, DELIMITER ',');
            """
        )
        n_rows = sum(1 for _ in open(tmp_csv, "rb")) - 1
        tmp_csv.replace(out_csv)
        touched.append(sid)
        print(f"  [fr_ban:{sid}] {n_rows:,} rooftops ({out_csv.stat().st_size/(1024*1024):.1f} MB)", flush=True)
    con.close()
    gz_path.unlink(missing_ok=True)
    marker.write_text(f"done {time.time():.0f}\n")
    print(f"[fr_ban] finished in {time.perf_counter()-t0:.1f}s", flush=True)
    return touched


def resolve_ch_gwr_url() -> str:
    req = urllib.request.Request(CH_STAC_URL, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=30) as r:
        data = json.loads(r.read())
    for feat in data.get("features", []):
        for k, asset in (feat.get("assets") or {}).items():
            href = asset.get("href", "")
            if "2056" in href and href.endswith(".csv.zip"):
                return href
    raise RuntimeError("Could not locate swisstopo 2056 csv.zip asset in STAC API")


def stage_ch_gwr(shards_by_id: dict[str, dict], tmp_root: Path, force: bool = False) -> list[str]:
    """Download Switzerland swisstopo Official Building Addresses (OGD) and transform LV95 -> WGS84."""
    marker = tmp_root / ".ch_gwr.done"
    if marker.exists() and not force:
        print("[ch_gwr] already staged", flush=True)
        return ["ch_li"]
    t0 = time.perf_counter()
    url = resolve_ch_gwr_url()
    zpath = download_curl(url, tmp_root / "ch_gwr_2056.csv.zip", min_bytes=10_000_000, force=force)
    ext_dir = tmp_root / "ch_gwr_ext"
    shutil.rmtree(ext_dir, ignore_errors=True)
    ext_dir.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(zpath) as zf:
        zf.extractall(ext_dir)
    csvs = list(ext_dir.rglob("*.csv"))
    if not csvs:
        raise RuntimeError("No CSV inside swisstopo ZIP")
    src_csv = csvs[0]

    out_csv = STAGING / "ch_li" / "extra_swisstopo.csv"
    tmp_csv = out_csv.with_suffix(".tmp.csv")
    con = duckdb.connect()
    try:
        con.execute("LOAD spatial;")
    except Exception:
        con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("SET threads=8;")
    # Inspect header to handle minor column naming changes across swisstopo releases
    cols = [r[0] for r in con.execute(f"DESCRIBE SELECT * FROM read_csv('{src_csv}', delim=';', header=true, all_varchar=true, ignore_errors=true)").fetchall()]
    col_map = {c.lower(): c for c in cols}
    c_e = col_map.get("adr_easting") or col_map.get("bdg_e") or col_map.get("adr_east") or col_map.get("gkode") or col_map.get("e")
    c_n = col_map.get("adr_northing") or col_map.get("bdg_n") or col_map.get("adr_north") or col_map.get("gkodn") or col_map.get("n")
    c_st = col_map.get("stn_label") or col_map.get("strname")
    c_hn = col_map.get("adr_number") or col_map.get("deinr")
    c_pc = col_map.get("zip_label") or col_map.get("dplz4")
    c_city = col_map.get("com_name") or col_map.get("dplzname") or "''"
    if not (c_e and c_n and c_st and c_hn):
        raise RuntimeError(f"Unexpected swisstopo columns: {cols}")
    pc_expr = f"REGEXP_EXTRACT(COALESCE(\"{c_pc}\", ''), '([0-9]{{4}})', 1)" if c_pc else "''"
    city_expr = f"TRIM(REGEXP_REPLACE(COALESCE(\"{c_city}\", ''), '^[0-9]{{4}}\\s+', ''))" if c_city != "''" else "''"
    con.execute(
        f"""
        COPY (
            WITH pts AS (
                SELECT
                    ST_Transform(ST_Point(TRY_CAST("{c_e}" AS DOUBLE), TRY_CAST("{c_n}" AS DOUBLE)), 'EPSG:2056', 'EPSG:4326', always_xy := true) AS geom,
                    TRIM(COALESCE("{c_hn}", '')) AS NUMBER,
                    TRIM(COALESCE("{c_st}", '')) AS STREET,
                    {city_expr} AS CITY,
                    {pc_expr} AS POSTCODE
                FROM read_csv('{src_csv}', delim=';', header=true, all_varchar=true, ignore_errors=true)
                WHERE TRY_CAST("{c_e}" AS DOUBLE) > 2000000
                  AND TRY_CAST("{c_n}" AS DOUBLE) > 1000000
                  AND TRIM(COALESCE("{c_hn}", '')) != ''
                  AND TRIM(COALESCE("{c_st}", '')) != ''
            )
            SELECT
                ROUND(ST_X(geom), 6) AS LON,
                ROUND(ST_Y(geom), 6) AS LAT,
                NUMBER, STREET, CITY, POSTCODE
            FROM pts
            WHERE ST_Y(geom) BETWEEN 45.7 AND 47.9 AND ST_X(geom) BETWEEN 5.9 AND 10.6
        ) TO '{tmp_csv}' (HEADER, DELIMITER ',');
        """
    )
    con.close()
    n_rows = sum(1 for _ in open(tmp_csv, "rb")) - 1
    tmp_csv.replace(out_csv)
    zpath.unlink(missing_ok=True)
    shutil.rmtree(ext_dir, ignore_errors=True)
    marker.write_text(f"done {time.time():.0f}\n")
    print(f"[ch_gwr:ch_li] {n_rows:,} official Swiss rooftops in {time.perf_counter()-t0:.1f}s", flush=True)
    return ["ch_li"]


def stage_osm_extract(key: str, shards_by_id: dict[str, dict], tmp_root: Path, force: bool = False) -> list[str]:
    url, target_sids = OSM_INTL[key]
    marker = tmp_root / f".osm_{key}.done"
    if marker.exists() and not force:
        print(f"[osm:{key}] already staged", flush=True)
        return target_sids
    t0 = time.perf_counter()
    pbf = download_curl(url, tmp_root / f"{key}.osm.pbf", min_bytes=5_000_000, force=force)
    raw_csv = tmp_root / f"{key}_raw_osm.csv"
    print(f"  [osm:{key}] extracting addr:* rooftops via texspace extract-osm-addresses ...", flush=True)
    subprocess.run(
        [str(TEXSPACE_BIN), "extract-osm-addresses", "--osm", str(pbf), "--out", str(raw_csv)],
        check=True,
    )
    pbf.unlink(missing_ok=True)
    con = duckdb.connect()
    con.execute("SET threads=8;")
    for sid in target_sids:
        min_lat, min_lon, max_lat, max_lon = shards_by_id[sid]["bbox"]
        out_csv = STAGING / sid / f"extra_osm_{key}.csv"
        tmp_csv = out_csv.with_suffix(".tmp.csv")
        con.execute(
            f"""
            COPY (
                SELECT LON, LAT, NUMBER, STREET, CITY, POSTCODE
                FROM read_csv('{raw_csv}', header=true, all_varchar=true, ignore_errors=true)
                WHERE TRY_CAST(LAT AS DOUBLE) BETWEEN {min_lat} AND {max_lat}
                  AND TRY_CAST(LON AS DOUBLE) BETWEEN {min_lon} AND {max_lon}
            ) TO '{tmp_csv}' (HEADER, DELIMITER ',');
            """
        )
        n_rows = sum(1 for _ in open(tmp_csv, "rb")) - 1
        tmp_csv.replace(out_csv)
        print(f"  [osm:{key}:{sid}] {n_rows:,} rooftops ({out_csv.stat().st_size/(1024*1024):.1f} MB)", flush=True)
    con.close()
    raw_csv.unlink(missing_ok=True)
    marker.write_text(f"done {time.time():.0f}\n")
    print(f"[osm:{key}] finished in {time.perf_counter()-t0:.1f}s", flush=True)
    return target_sids


def enrich_postcodes_from_extras(shards_by_id: dict[str, dict], target_shards: list[str] | None = None) -> list[str]:
    """Zero-download sweep: derive missing postal code centroids from ALL `extra_*.csv` files
    (France BAN, Switzerland swisstopo, Brazil CNEFE 8-digit CEPs, US NAD, UK PPD, AU G-NAF,
    Canada StatCan, OSM extracts) and append missing postcodes into `staging/<shard>/postcodes.tsv`."""
    t0 = time.perf_counter()
    con = duckdb.connect()
    con.execute("SET threads=8;")
    touched: list[str] = []
    tot_added = 0

    sdirs = (
        [STAGING / s for s in target_shards]
        if target_shards
        else sorted(p for p in STAGING.iterdir() if p.is_dir() and not p.name.startswith("_"))
    )
    for sdir in sdirs:
        sid = sdir.name
        extras = sorted(p for p in sdir.glob("extra_*.csv") if p.stat().st_size > 128)
        if not extras:
            continue
        pc_tsv = sdir / "postcodes.tsv"
        existing: set[str] = set()
        if pc_tsv.exists():
            with open(pc_tsv, "r", encoding="utf-8", errors="ignore") as f:
                next(f, None)
                for ln in f:
                    c0 = ln.split("\t", 1)[0].strip().lower()
                    if c0:
                        existing.add(c0)
        new_rows: list[tuple[str, float, float, float, float, float, float, int]] = []
        agg: dict[str, list[float]] = {}
        for csvp in extras:
            try:
                rows = con.execute(
                    f"""
                    SELECT
                        TRIM(POSTCODE) AS pc,
                        AVG(TRY_CAST(LAT AS DOUBLE)) AS lat,
                        AVG(TRY_CAST(LON AS DOUBLE)) AS lon,
                        MIN(TRY_CAST(LAT AS DOUBLE)) AS min_la,
                        MIN(TRY_CAST(LON AS DOUBLE)) AS min_lo,
                        MAX(TRY_CAST(LAT AS DOUBLE)) AS max_la,
                        MAX(TRY_CAST(LON AS DOUBLE)) AS max_lo,
                        COUNT(*) AS n
                    FROM read_csv('{csvp}', header=true, all_varchar=true, ignore_errors=true)
                    WHERE POSTCODE IS NOT NULL
                      AND LENGTH(TRIM(POSTCODE)) BETWEEN 4 AND 10
                      AND TRY_CAST(LAT AS DOUBLE) IS NOT NULL
                      AND TRY_CAST(LON AS DOUBLE) IS NOT NULL
                    GROUP BY 1
                    """
                ).fetchall()
            except Exception:
                continue
            for pc, lat, lon, min_la, min_lo, max_la, max_lo, cnt in rows:
                pcl = pc.strip().lower()
                if not pcl or pcl in existing:
                    continue
                if not any(ch.isdigit() for ch in pcl):
                    continue
                if abs(lat) > 90 or abs(lon) > 180 or (abs(lat) < 0.01 and abs(lon) < 0.01):
                    continue
                existing.add(pcl)
                new_rows.append((pc.strip(), lat, lon, min_la, min_lo, max_la, max_lo, int(cnt)))
        if new_rows:
            if not pc_tsv.exists():
                pc_tsv.write_text("postcode\tcity\tcountry\tlat\tlon\tmin_lat\tmin_lon\tmax_lat\tmax_lon\tcount\n", encoding="utf-8")
            cc = (shards_by_id.get(sid) or {}).get("country", "") or sid.split("_")[0].upper()
            with open(pc_tsv, "a", encoding="utf-8") as f:
                for pc, lat, lon, min_la, min_lo, max_la, max_lo, cnt in new_rows:
                    f.write(f"{pc}\t\t{cc}\t{lat:.6f}\t{lon:.6f}\t{min_la:.6f}\t{min_lo:.6f}\t{max_la:.6f}\t{max_lo:.6f}\t{cnt}\n")
            touched.append(sid)
            tot_added += len(new_rows)
            print(f"  [postcodes:{sid}] +{len(new_rows):,} postcodes derived from extra_*.csv", flush=True)
    con.close()
    print(f"[postcodes] added {tot_added:,} postcodes across {len(touched)} shards in {time.perf_counter()-t0:.1f}s", flush=True)
    return touched


def main() -> None:
    ap = argparse.ArgumentParser(description="Stage EU + JP + NZ open address & postcode registries")
    ap.add_argument(
        "--sources",
        default="fr_ban,postcodes",
        help="Comma-separated sources: fr_ban,ch_gwr,de_extra,nz_osm,es_osm,jp_osm,postcodes",
    )
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    shards_by_id = load_manifest()
    tmp_root = STAGING / "_registries" / "intl"
    tmp_root.mkdir(parents=True, exist_ok=True)
    srcs = [s.strip().lower() for s in args.sources.split(",") if s.strip()]
    touched: set[str] = set()

    if "fr_ban" in srcs:
        touched.update(stage_fr_ban(shards_by_id, tmp_root, args.force))
    if "ch_gwr" in srcs:
        touched.update(stage_ch_gwr(shards_by_id, tmp_root, args.force))
    if "de_extra" in srcs:
        touched.update(stage_osm_extract("de_be", shards_by_id, tmp_root, args.force))
        touched.update(stage_osm_extract("de_by", shards_by_id, tmp_root, args.force))
    if "nz_osm" in srcs:
        touched.update(stage_osm_extract("nz_nz", shards_by_id, tmp_root, args.force))
    if "es_osm" in srcs:
        touched.update(stage_osm_extract("es_pt", shards_by_id, tmp_root, args.force))
    if "jp_osm" in srcs:
        touched.update(stage_osm_extract("jp_all", shards_by_id, tmp_root, args.force))
    if "postcodes" in srcs:
        touched.update(enrich_postcodes_from_extras(shards_by_id))

    print(f"\n[intl] touched shards ({len(touched)}): {','.join(sorted(touched))}", flush=True)


if __name__ == "__main__":
    main()
