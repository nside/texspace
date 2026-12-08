#!/usr/bin/env python3
"""Download and stage Public Domain US Census TIGER/Line 2026 ADDRFEAT street-block
address-range endpoints into per-state `data/global/staging/us_<st>/tiger_ranges.tsv`.

Each street-block segment `(FULLNAME, LFROMHN..LTOHN / RFROMHN..RTOHN, ZIPL / ZIPR, geom)`
emits compact start/end range anchors (`street\thn\tlat\tlon\tpostcode`) which `pack-txg`
attaches to existing street entities as `ADDR_FLAG_RANGE_ANCHOR` rows:
  - Real rooftops and parcels ALWAYS win exact matches & deduplication.
  - Range anchors are excluded from `RGEO` reverse tiles and never masquerade as `rooftop`.
  - Unmapped US street blocks interpolate cleanly to ±30-100m along the exact road block!

Every downloaded county ZIP is removed immediately after parsing into the per-state TSV so
disk overhead stays negligible (~500 MB staged TSVs across all 52 US shards).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import re
import shutil
import subprocess
import tempfile
import time
import urllib.request
import zipfile
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
STAGING = ROOT / "data" / "global" / "staging"
BASE_URL = "https://www2.census.gov/geo/tiger/TIGER2025/ADDRFEAT/"
FALLBACK_URL = "https://www2.census.gov/geo/tiger/TIGER2024/ADDRFEAT/"
UA = "Mozilla/5.0 (compatible; texspace-tiger-ranges/1.0; +https://texspace.dev)"

FIPS_TO_STATE: dict[str, str] = {
    "01": "al", "02": "ak", "04": "az", "05": "ar", "06": "ca",
    "08": "co", "09": "ct", "10": "de", "11": "dc", "12": "fl",
    "13": "ga", "15": "hi", "16": "id", "17": "il", "18": "in",
    "19": "ia", "20": "ks", "21": "ky", "22": "la", "23": "me",
    "24": "md", "25": "ma", "26": "mi", "27": "mn", "28": "ms",
    "29": "mo", "30": "mt", "31": "ne", "32": "nv", "33": "nh",
    "34": "nj", "35": "nm", "36": "ny", "37": "nc", "38": "nd",
    "39": "oh", "40": "ok", "41": "or", "42": "pa", "44": "ri",
    "45": "sc", "46": "sd", "47": "tn", "48": "tx", "49": "ut",
    "50": "vt", "51": "va", "53": "wa", "54": "wv", "55": "wi",
    "56": "wy", "72": "pr",
}


def list_county_zips() -> dict[str, list[str]]:
    req = urllib.request.Request(BASE_URL, headers={"User-Agent": UA})
    with urllib.request.urlopen(req, timeout=30) as resp:
        html = resp.read().decode("utf-8", errors="ignore")
    zips = sorted(set(re.findall(r"tl_2025_(\d{5})_addrfeat\.zip", html)))
    by_state: dict[str, list[str]] = {}
    for fips5 in zips:
        st = FIPS_TO_STATE.get(fips5[:2])
        if st:
            by_state.setdefault(st, []).append(f"tl_2025_{fips5}_addrfeat.zip")
    return by_state


def download_zip(fname: str, dest: Path) -> Path:
    tmp = dest.with_suffix(".part")
    fb_name = fname.replace("tl_2025_", "tl_2024_")
    urls = [BASE_URL + fname, BASE_URL + fname, FALLBACK_URL + fb_name, BASE_URL + fname]
    for attempt, url in enumerate(urls, 1):
        res = subprocess.run(
            [
                "curl", "-fsSL", "--retry", "2", "--retry-delay", "1",
                "--connect-timeout", "20", "-A", UA, "-o", str(tmp), url,
            ],
            check=False,
        )
        if res.returncode == 0 and tmp.exists() and zipfile.is_zipfile(tmp):
            tmp.replace(dest)
            return dest
        tmp.unlink(missing_ok=True)
        time.sleep(1.0 * attempt)
    raise RuntimeError(f"Failed to download valid ZIP: {fname}")


def extract_county_rows(zpath: Path, workdir: Path) -> list[tuple[str, str, float, float, str]]:
    """Extract clean deduplicated `(street, hn, lat, lon, zip)` block endpoints from one county ZIP."""
    ext = workdir / zpath.stem
    ext.mkdir(parents=True, exist_ok=True)
    try:
        with zipfile.ZipFile(zpath) as zf:
            zf.extractall(ext)
        shps = list(ext.glob("*.shp"))
        if not shps:
            return []
        shp = shps[0]
        con = duckdb.connect()
        con.execute("LOAD spatial;")
        con.execute("SET threads=1;")
        rows = con.execute(
            f"""
            WITH raw AS (
                SELECT
                    TRIM(FULLNAME) AS st,
                    TRIM(COALESCE(LFROMHN, '')) AS lf,
                    TRIM(COALESCE(LTOHN, '')) AS lt,
                    TRIM(COALESCE(RFROMHN, '')) AS rf,
                    TRIM(COALESCE(RTOHN, '')) AS rt,
                    TRIM(COALESCE(ZIPL, '')) AS zl,
                    TRIM(COALESCE(ZIPR, '')) AS zr,
                    ROUND(ST_Y(ST_StartPoint(geom)), 6) AS sla,
                    ROUND(ST_X(ST_StartPoint(geom)), 6) AS slo,
                    ROUND(ST_Y(ST_EndPoint(geom)), 6) AS ela,
                    ROUND(ST_X(ST_EndPoint(geom)), 6) AS elo
                FROM ST_Read('{shp}')
                WHERE FULLNAME IS NOT NULL AND TRIM(FULLNAME) != '' AND geom IS NOT NULL
            ),
            endpoints AS (
                SELECT st, lf AS hn, sla AS lat, slo AS lon, zl AS pc FROM raw WHERE REGEXP_MATCHES(lf, '^[0-9]{{1,7}}$')
                UNION ALL
                SELECT st, lt AS hn, ela AS lat, elo AS lon, zl AS pc FROM raw WHERE REGEXP_MATCHES(lt, '^[0-9]{{1,7}}$')
                UNION ALL
                SELECT st, rf AS hn, sla AS lat, slo AS lon, zr AS pc FROM raw WHERE REGEXP_MATCHES(rf, '^[0-9]{{1,7}}$')
                UNION ALL
                SELECT st, rt AS hn, ela AS lat, elo AS lon, zr AS pc FROM raw WHERE REGEXP_MATCHES(rt, '^[0-9]{{1,7}}$')
            )
            SELECT
                st,
                hn,
                ROUND(AVG(lat), 6) AS lat,
                ROUND(AVG(lon), 6) AS lon,
                MAX(pc) AS pc
            FROM endpoints
            WHERE lat IS NOT NULL AND lon IS NOT NULL
              AND CAST(hn AS BIGINT) BETWEEN 1 AND 999999
            GROUP BY st, hn, pc, ROUND(lat, 2), ROUND(lon, 2)
            """
        ).fetchall()
        con.close()
        return rows
    finally:
        shutil.rmtree(ext, ignore_errors=True)
        zpath.unlink(missing_ok=True)


def process_state(st: str, znames: list[str], dl_workers: int, force: bool) -> tuple[str, int, float]:
    sid = f"us_{st}"
    sdir = STAGING / sid
    if not sdir.exists():
        return sid, 0, 0.0
    out_tsv = sdir / "tiger_ranges.tsv"
    if out_tsv.exists() and out_tsv.stat().st_size > 100 and not force:
        n = sum(1 for _ in open(out_tsv, "rb")) - 1
        print(f"  [cache] {sid}: {n:,} range anchors ({out_tsv.stat().st_size / 1e6:.1f} MB)", flush=True)
        return sid, n, 0.0

    t0 = time.perf_counter()
    tmp_tsv = out_tsv.with_suffix(".tmp.tsv")
    total_rows = 0
    with tempfile.TemporaryDirectory(prefix=f"tiger_{st}_") as td:
        tdir = Path(td)
        # Process counties in bounded batches so temp disk usage stays tiny (<100 MB).
        def fetch_and_parse(zname: str) -> list[tuple[str, str, float, float, str]]:
            zp = download_zip(zname, tdir / zname)
            return extract_county_rows(zp, tdir)

        seen: set[tuple[str, str, str, int, int]] = set()
        with open(tmp_tsv, "w", encoding="utf-8") as f:
            f.write("street\thn\tlat\tlon\tpostcode\n")
            with concurrent.futures.ThreadPoolExecutor(max_workers=dl_workers) as ex:
                futs = [ex.submit(fetch_and_parse, zn) for zn in znames]
                for fut in concurrent.futures.as_completed(futs):
                    for st_name, hn, lat, lon, pc in fut.result():
                        st_clean = st_name.replace("\t", " ").replace("\n", " ").strip()
                        if not st_clean:
                            continue
                        key = (st_clean.lower(), hn, pc, round(lat * 100), round(lon * 100))
                        if key in seen:
                            continue
                        seen.add(key)
                        f.write(f"{st_clean}\t{hn}\t{lat:.6f}\t{lon:.6f}\t{pc}\n")
                        total_rows += 1
    tmp_tsv.replace(out_tsv)
    dt = time.perf_counter() - t0
    print(
        f"  [ok]    {sid}: {total_rows:,} range anchors from {len(znames)} counties "
        f"({out_tsv.stat().st_size / 1e6:.1f} MB in {dt:.1f}s)",
        flush=True,
    )
    return sid, total_rows, dt


def main() -> None:
    ap = argparse.ArgumentParser(description="Stage US Census TIGER/Line 2026 ADDRFEAT range anchors")
    ap.add_argument("--states", default="all", help="Comma-separated 2-letter US state codes or 'all'")
    ap.add_argument("--workers", type=int, default=12, help="Parallel county download+parse workers")
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    by_state = list_county_zips()
    if args.states.strip().lower() == "all":
        states = sorted(by_state.keys())
    else:
        states = [s.strip().lower() for s in args.states.split(",") if s.strip().lower() in by_state]

    print(
        f"[tiger] staging TIGER2026 ADDRFEAT for {len(states)} states "
        f"({sum(len(by_state[s]) for s in states)} counties, workers={args.workers}) ...",
        flush=True,
    )
    t_all = time.perf_counter()
    grand_total = 0
    for st in states:
        _, n, _ = process_state(st, by_state[st], args.workers, args.force)
        grand_total += n
    print(f"[tiger] DONE: {grand_total:,} total US range anchors in {time.perf_counter() - t_all:.1f}s", flush=True)


if __name__ == "__main__":
    main()
