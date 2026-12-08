#!/usr/bin/env python3
"""Download and stage official OGL-Canada GeoGratis National Road Network (NRN)
street-block address-range endpoints into `data/global/staging/ca_*/tiger_ranges.tsv`.

Plugs directly into `texspace pack-txg`'s `ADDR_FLAG_RANGE_ANCHOR` pipeline (zero Rust changes):
  - Real rooftops (`extra_statcan.csv` + Overture + OSM) ALWAYS win exact matches & dedup.
  - Range anchors are excluded from `RGEO` reverse tiles and never masquerade as `rooftop`.
  - Unmapped Canadian street blocks interpolate cleanly to ±30-100m along the road block!
"""

from __future__ import annotations

import concurrent.futures
import shutil
import subprocess
import tempfile
import time
import zipfile
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
STAGING = ROOT / "data" / "global" / "staging"
BASE = "https://ftp.maps.canada.ca/pub/nrcan_rncan/vector/geobase_nrn_rrn"
UA = "Mozilla/5.0 (compatible; texspace-ca-nrn/1.0; +https://texspace.dev)"

SHARD_TO_PROVS: dict[str, list[str]] = {
    "ca_on": ["on"],
    "ca_qc": ["qc"],
    "ca_west": ["ab", "sk", "mb", "yt", "nt", "nu"],
    "ca_east": ["nb", "pe", "nl"],
}


def fetch_prov_rows(prov: str, tdir: Path) -> list[tuple[str, str, float, float]]:
    url = f"{BASE}/{prov}/nrn_rrn_{prov}_shp_en.zip"
    zp = tdir / f"nrn_{prov}.zip"
    ext = tdir / f"ext_{prov}"
    try:
        subprocess.run(
            ["curl", "-fsSL", "--retry", "3", "--retry-delay", "2", "-A", UA, "-o", str(zp), url],
            check=True,
        )
        ext.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(zp) as zf:
            for member in zf.namelist():
                if "ROADSEG" in member.upper():
                    zf.extract(member, ext)
        shps = list(ext.rglob("*ROADSEG*.shp"))
        if not shps:
            return []
        shp = shps[0]
        con = duckdb.connect()
        con.execute("LOAD spatial;")
        con.execute("SET threads=2;")
        rows = con.execute(
            f"""
            WITH raw AS (
                SELECT
                    TRIM(COALESCE(L_STNAME_C, '')) AS lst,
                    TRIM(COALESCE(R_STNAME_C, '')) AS rst,
                    COALESCE(L_HNUMF, 0) AS lf,
                    COALESCE(L_HNUML, 0) AS lt,
                    COALESCE(R_HNUMF, 0) AS rf,
                    COALESCE(R_HNUML, 0) AS rt,
                    LOWER(COALESCE(L_ADDDIRFG, '')) AS ldir,
                    LOWER(COALESCE(R_ADDDIRFG, '')) AS rdir,
                    ROUND(ST_Y(ST_StartPoint(geom)), 6) AS sla,
                    ROUND(ST_X(ST_StartPoint(geom)), 6) AS slo,
                    ROUND(ST_Y(ST_EndPoint(geom)), 6) AS ela,
                    ROUND(ST_X(ST_EndPoint(geom)), 6) AS elo
                FROM ST_Read('{shp}')
                WHERE geom IS NOT NULL
                  AND (COALESCE(L_HNUMF, 0) > 0 OR COALESCE(R_HNUMF, 0) > 0)
            ),
            endpoints AS (
                SELECT lst AS st, CAST(lf AS VARCHAR) AS hn,
                       CASE WHEN CONTAINS(ldir, 'opposite') THEN ela ELSE sla END AS lat,
                       CASE WHEN CONTAINS(ldir, 'opposite') THEN elo ELSE slo END AS lon
                FROM raw WHERE lst != '' AND lst NOT IN ('None', 'Unknown') AND lf BETWEEN 1 AND 999999
                UNION ALL
                SELECT lst AS st, CAST(lt AS VARCHAR) AS hn,
                       CASE WHEN CONTAINS(ldir, 'opposite') THEN sla ELSE ela END AS lat,
                       CASE WHEN CONTAINS(ldir, 'opposite') THEN slo ELSE elo END AS lon
                FROM raw WHERE lst != '' AND lst NOT IN ('None', 'Unknown') AND lt BETWEEN 1 AND 999999
                UNION ALL
                SELECT rst AS st, CAST(rf AS VARCHAR) AS hn,
                       CASE WHEN CONTAINS(rdir, 'opposite') THEN ela ELSE sla END AS lat,
                       CASE WHEN CONTAINS(rdir, 'opposite') THEN elo ELSE slo END AS lon
                FROM raw WHERE rst != '' AND rst NOT IN ('None', 'Unknown') AND rf BETWEEN 1 AND 999999
                UNION ALL
                SELECT rst AS st, CAST(rt AS VARCHAR) AS hn,
                       CASE WHEN CONTAINS(rdir, 'opposite') THEN sla ELSE ela END AS lat,
                       CASE WHEN CONTAINS(rdir, 'opposite') THEN slo ELSE elo END AS lon
                FROM raw WHERE rst != '' AND rst NOT IN ('None', 'Unknown') AND rt BETWEEN 1 AND 999999
            )
            SELECT st, hn, ROUND(AVG(lat), 6) AS lat, ROUND(AVG(lon), 6) AS lon
            FROM endpoints
            WHERE lat BETWEEN 41.0 AND 84.0 AND lon BETWEEN -142.0 AND -52.0
            GROUP BY st, hn, ROUND(lat, 2), ROUND(lon, 2)
            """
        ).fetchall()
        con.close()
        return rows
    finally:
        shutil.rmtree(ext, ignore_errors=True)
        zp.unlink(missing_ok=True)


def main() -> None:
    t_all = time.perf_counter()
    grand = 0
    for sid, provs in SHARD_TO_PROVS.items():
        out_tsv = STAGING / sid / "tiger_ranges.tsv"
        if out_tsv.exists() and out_tsv.stat().st_size > 100:
            n = sum(1 for _ in open(out_tsv, "rb")) - 1
            print(f"  [cache] {sid}: {n:,} range anchors", flush=True)
            grand += n
            continue
        t0 = time.perf_counter()
        tmp = out_tsv.with_suffix(".tmp.tsv")
        seen: set[tuple[str, str, int, int]] = set()
        n = 0
        with tempfile.TemporaryDirectory(prefix=f"ca_nrn_{sid}_") as td:
            tdir = Path(td)
            with open(tmp, "w", encoding="utf-8") as f:
                f.write("street\thn\tlat\tlon\tpostcode\n")
                with concurrent.futures.ThreadPoolExecutor(max_workers=1) as ex:
                    futs = {ex.submit(fetch_prov_rows, p, tdir): p for p in provs}
                    for fut in concurrent.futures.as_completed(futs):
                        for st_name, hn, lat, lon in fut.result():
                            st_c = st_name.replace("\t", " ").replace("\n", " ").strip()
                            if not st_c:
                                continue
                            key = (st_c.lower(), hn, round(lat * 100), round(lon * 100))
                            if key in seen:
                                continue
                            seen.add(key)
                            f.write(f"{st_c}\t{hn}\t{lat:.6f}\t{lon:.6f}\t\n")
                            n += 1
        tmp.replace(out_tsv)
        grand += n
        print(
            f"  [ok]    {sid} ({','.join(provs)}): {n:,} range anchors "
            f"({out_tsv.stat().st_size / 1e6:.1f} MB in {time.perf_counter() - t0:.1f}s)",
            flush=True,
        )
    print(f"[ca_nrn] DONE: {grand:,} Canadian range anchors in {time.perf_counter() - t_all:.1f}s", flush=True)


if __name__ == "__main__":
    main()
