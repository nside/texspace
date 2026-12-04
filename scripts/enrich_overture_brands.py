#!/usr/bin/env python3
"""Stream canonical Overture Maps `brand.names.primary` once via DuckDB columnar S3 scan
and attach an 8th `brand` column onto every cached `data/global/staging/<shard>/places.tsv`.

Zero geometry or map columns are downloaded from S3 — only `(id, brand.names.primary)` for
open places with `confidence >= 0.78` and non-null brand.

License: Overture Maps Places — CDLA-Permissive-2.0.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import time
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
STAGING = ROOT / "data" / "global" / "staging"
BRANDS_PARQUET = STAGING / "_overture_brands.parquet"


def fetch_global_brands_parquet(release: str, out_pq: Path, force: bool = False) -> Path:
    if out_pq.exists() and out_pq.stat().st_size > 1_000_000 and not force:
        print(
            f"[brands] using cached {out_pq} ({out_pq.stat().st_size/(1024*1024):.1f} MB)",
            flush=True,
        )
        return out_pq

    out_pq.parent.mkdir(parents=True, exist_ok=True)
    tmp = out_pq.with_suffix(".tmp.parquet")
    place_uri = f"s3://overturemaps-us-west-2/release/{release}/theme=places/type=place/*.parquet"
    t0 = time.perf_counter()
    print(f"[brands] streaming (id, brand) from Overture {release} S3 Parquet -> {out_pq} ...", flush=True)

    con = duckdb.connect()
    con.execute("INSTALL httpfs; LOAD httpfs;")
    con.execute("SET s3_region='us-west-2';")
    con.execute("SET s3_access_key_id='';")
    con.execute("SET s3_secret_access_key='';")
    con.execute("SET threads=12;")
    con.execute("SET http_retries=5;")
    con.execute("SET http_retry_wait_ms=400;")
    con.execute(
        f"""
        COPY (
            SELECT
                id,
                REPLACE(REPLACE(TRIM(brand.names.primary), CHR(9), ' '), CHR(10), ' ') AS brand
            FROM read_parquet('{place_uri}', filename=false)
            WHERE brand.names.primary IS NOT NULL
              AND LENGTH(TRIM(brand.names.primary)) >= 2
              AND LENGTH(TRIM(brand.names.primary)) <= 64
              AND COALESCE(operating_status, 'open') = 'open'
              AND confidence >= 0.78
        ) TO '{tmp}' (FORMAT PARQUET, COMPRESSION ZSTD);
        """
    )
    con.close()
    tmp.replace(out_pq)
    print(
        f"[brands] cached {out_pq.stat().st_size/(1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )
    return out_pq


def attach_brands_to_shard(ptsv: Path, brand_map: dict[str, str], force: bool = False) -> tuple[str, int, int]:
    sid = ptsv.parent.name
    with open(ptsv, "r", encoding="utf-8", errors="ignore") as f:
        header = f.readline().rstrip("\r\n")
    hcols = header.split("\t")
    if len(hcols) >= 8 and hcols[7] == "brand" and not force:
        return sid, 0, 0

    tmp = ptsv.with_suffix(".brand_tmp.tsv")
    total = 0
    matched = 0
    with open(ptsv, "r", encoding="utf-8", errors="ignore") as src, open(tmp, "w", encoding="utf-8") as dst:
        first = src.readline()
        dst.write("id\tname\tcategory\tconfidence\tlat\tlon\talt_names\tbrand\n")
        for line in src:
            line = line.rstrip("\r\n")
            if not line:
                continue
            cols = line.split("\t")
            if len(cols) < 6:
                continue
            oid = cols[0]
            alt = cols[6] if len(cols) >= 7 else ""
            br = brand_map.get(oid, "")
            if br:
                matched += 1
            total += 1
            dst.write(f"{oid}\t{cols[1]}\t{cols[2]}\t{cols[3]}\t{cols[4]}\t{cols[5]}\t{alt}\t{br}\n")
    tmp.replace(ptsv)
    return sid, matched, total


def main() -> None:
    ap = argparse.ArgumentParser(description="Enrich staged Overture places.tsv files with brand.names.primary")
    ap.add_argument("--release", default="", help="Overture release (defaults to config/global_shards.json)")
    ap.add_argument("--shards", default="", help="Optional comma-separated shard IDs (default: all staged)")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    release = args.release.strip() or json.loads(MANIFEST_PATH.read_text())["release"]
    pq = fetch_global_brands_parquet(release, BRANDS_PARQUET, force=args.force)

    t0 = time.perf_counter()
    con = duckdb.connect()
    rows = con.execute(f"SELECT id, brand FROM read_parquet('{pq}')").fetchall()
    con.close()
    brand_map = {r[0]: r[1] for r in rows}
    print(f"[brands] loaded {len(brand_map):,} branded Overture IDs in {time.perf_counter()-t0:.1f}s", flush=True)

    wanted = {s.strip() for s in args.shards.split(",") if s.strip()}
    targets = [
        p for p in sorted(STAGING.glob("*/places.tsv"))
        if not wanted or p.parent.name in wanted
    ]
    t1 = time.perf_counter()
    tot_matched = 0
    tot_rows = 0
    touched = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        for sid, m, n in pool.map(lambda p: attach_brands_to_shard(p, brand_map, args.force), targets):
            if n > 0:
                touched += 1
                tot_matched += m
                tot_rows += n
    print(
        f"[brands] attached {tot_matched:,} brand aliases across {touched}/{len(targets)} shards "
        f"({tot_rows:,} places scanned) in {time.perf_counter()-t1:.1f}s",
        flush=True,
    )


if __name__ == "__main__":
    main()
