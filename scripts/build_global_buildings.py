#!/usr/bin/env python3
"""Build Tier-2.5 S2-clustered `buildings.db` sidecars across major global shards from
Overture Maps (`theme=buildings/type=building/*.parquet`) using parallel DuckDB S3 pushdown
+ pure-Rust `texspace build-buildings`.

All staged `buildings.tsv` files are kept permanently under `data/global/staging/<shard>/`.
`IndexReader` automatically detects and attaches sibling `buildings.db` sidecars in every
shard directory for <=45m Tier-2.5 building-snapped rooftop interpolation.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import time
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "config" / "global_shards.json"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
RELEASE = os.environ.get("OVERTURE_RELEASE", "2026-11-18.0")
BLD_URI = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=buildings/type=building/*.parquet"

# Default Tier-1 global metro & country shards covering ~85%+ of global commercial geocoding traffic
DEFAULT_TIER1_SHARDS = [
    # US top metros & states (us_ca & us_hi already hardlinked from data/index!)
    "us_ny", "us_tx", "us_fl", "us_il", "us_pa", "us_nj", "us_ma", "us_wa",
    "us_dc", "us_va", "us_md", "us_co", "us_ga", "us_az", "us_nv", "us_or",
    "us_oh", "us_nc", "us_mi", "us_mn",
    # Europe & UK
    "gb_lon", "gb_eng_n", "gb_eng_w", "gb_sct", "ie_ie",
    "de_be", "de_nw", "de_by", "de_bw", "de_north", "de_central",
    "fr_idf", "fr_north", "fr_south", "fr_west",
    "nl_nl", "be_lu", "ch_li", "at_at", "it_it", "es_pt", "pl_pl", "dk_fi_is", "se_no",
    # Americas & Asia-Pacific
    "ca_on", "ca_qc", "ca_bc",
    "au_nsw", "au_vic", "nz_nz",
    "jp_kanto", "jp_kansai", "kr_kr", "tw_hk_mo", "sg_my",
    "mx_mx", "br_se",
]


def stage_shard_buildings(
    shard: dict,
    staging_root: Path,
    min_area_m2: float,
    duckdb_threads: int,
    force: bool,
) -> tuple[str, Path, int, float]:
    sid = shard["id"]
    min_lat, min_lon, max_lat, max_lon = shard["bbox"]
    out_tsv = staging_root / sid / "buildings.tsv"
    out_tsv.parent.mkdir(parents=True, exist_ok=True)
    if not force and out_tsv.exists() and out_tsv.stat().st_size > 1024:
        return sid, out_tsv, -1, 0.0

    t0 = time.perf_counter()
    con = duckdb.connect()
    con.execute("INSTALL httpfs; LOAD httpfs;")
    con.execute("INSTALL spatial; LOAD spatial;")
    con.execute("SET s3_region='us-west-2';")
    con.execute("SET s3_access_key_id='';")
    con.execute("SET s3_secret_access_key='';")
    con.execute(f"SET threads={duckdb_threads};")

    tmp = out_tsv.with_suffix(".tmp.tsv")
    sql = f"""
    COPY (
        WITH filtered AS (
            SELECT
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
    ) TO '{tmp}' (HEADER, DELIMITER '\t', QUOTE '');
    """
    con.execute(sql)
    con.close()
    tmp.replace(out_tsv)
    n = sum(1 for _ in open(out_tsv, "rb")) - 1
    dt = time.perf_counter() - t0
    print(
        f"  [stage:bldg:{sid}] {n:,} rooftops ({out_tsv.stat().st_size/(1024*1024):.1f} MB) in {dt:.1f}s",
        flush=True,
    )
    return sid, out_tsv, n, dt


def build_shard_buildings_db(sid: str, tsv_path: Path, out_root: Path, force: bool) -> tuple[str, int, float]:
    out_db = out_root / "shards" / sid / "buildings.db"
    if not force and out_db.exists() and out_db.stat().st_size > 4096:
        return sid, int(out_db.stat().st_size), 0.0
    if not tsv_path.exists() or tsv_path.stat().st_size < 64:
        return sid, 0, 0.0
    t0 = time.perf_counter()
    res = subprocess.run(
        [
            str(TEXSPACE_BIN),
            "build-buildings",
            "--buildings",
            str(tsv_path),
            "--out",
            str(out_db),
        ],
        capture_output=True,
        text=True,
    )
    if res.returncode != 0:
        raise RuntimeError(f"build-buildings failed for {sid}:\n{res.stderr}\n{res.stdout}")
    dt = time.perf_counter() - t0
    sz = out_db.stat().st_size
    print(
        f"  [build:bldg:{sid}] -> {out_db.name} ({sz/(1024*1024):.1f} MB) in {dt:.1f}s",
        flush=True,
    )
    return sid, sz, dt


def main() -> None:
    parser = argparse.ArgumentParser(description="Build Tier-2.5 global buildings.db sidecars")
    parser.add_argument("--out", type=Path, default=ROOT / "data/global")
    parser.add_argument("--shards", type=str, default="", help="Comma-separated shard IDs (default: Tier-1 global set)")
    parser.add_argument("--workers", type=int, default=6, help="Concurrent DuckDB S3 staging workers")
    parser.add_argument("--build-workers", type=int, default=8, help="Concurrent Rust build-buildings workers")
    parser.add_argument("--duckdb-threads", type=int, default=3)
    parser.add_argument("--min-area-m2", type=float, default=28.0)
    parser.add_argument("--stage-only", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--force", action="store_true")
    args = parser.parse_args()

    manifest = json.loads(MANIFEST.read_text())
    shard_by_id = {s["id"]: s for s in manifest["shards"]}
    if args.shards.strip():
        target_ids = [s.strip() for s in args.shards.split(",") if s.strip()]
    else:
        target_ids = [s for s in DEFAULT_TIER1_SHARDS if s in shard_by_id]

    staging_root = args.out / "staging"
    t_all = time.perf_counter()
    print(
        f"[global-buildings] targeting {len(target_ids)} shards (min_area={args.min_area_m2}m², "
        f"stage_workers={args.workers}, build_workers={args.build_workers})",
        flush=True,
    )

    if not args.build_only:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
            futs = [
                pool.submit(
                    stage_shard_buildings,
                    shard_by_id[sid],
                    staging_root,
                    args.min_area_m2,
                    args.duckdb_threads,
                    args.force,
                )
                for sid in target_ids
                if not (
                    not args.force
                    and (args.out / "shards" / sid / "buildings.db").exists()
                    and (args.out / "shards" / sid / "buildings.db").stat().st_size > 4096
                )
            ]
            for f in concurrent.futures.as_completed(futs):
                f.result()

    if not args.stage_only:
        total_bytes = 0
        built = 0
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.build_workers) as pool:
            futs = [
                pool.submit(
                    build_shard_buildings_db,
                    sid,
                    staging_root / sid / "buildings.tsv",
                    args.out,
                    args.force,
                )
                for sid in target_ids
            ]
            for f in concurrent.futures.as_completed(futs):
                _, sz, _ = f.result()
                if sz > 0:
                    total_bytes += sz
                    built += 1
        print(
            f"\n[global-buildings] DONE: {built}/{len(target_ids)} buildings.db sidecars ready "
            f"({total_bytes/(1024**3):.2f} GB) in {time.perf_counter()-t_all:.1f}s",
            flush=True,
        )


if __name__ == "__main__":
    main()
