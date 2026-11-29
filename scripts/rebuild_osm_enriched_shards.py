#!/usr/bin/env python3
"""Rebuild specific global shards from already-cached NVMe staging files + extra authoritative
OpenAddresses/OSM rooftop CSV feeds (e.g. UK `gb_addresses.csv`, Ireland, South Korea, South Africa,
Puerto Rico) in parallel."""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "config" / "global_shards.json"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"


def rebuild_one(shard: dict, out_root: Path, extra_oa: list[Path]) -> tuple[str, float]:
    sid = shard["id"]
    min_lat, min_lon, max_lat, max_lon = shard["bbox"]
    sdir = out_root / "staging" / sid
    core_db = out_root / "shards" / sid / "core.db"
    t0 = time.perf_counter()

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
        f"--bbox={min_lat},{min_lon},{max_lat},{max_lon}",
        "--no-audit",
    ]
    base_addr = sdir / "addresses.csv"
    if base_addr.exists() and base_addr.stat().st_size > 64:
        cmd += ["--oa", str(base_addr)]
    for oa in extra_oa:
        if oa.exists() and oa.stat().st_size > 64:
            cmd += ["--oa", str(oa)]
    gn = sdir / "geonames.tsv"
    if gn.exists() and gn.stat().st_size > 0:
        cmd += ["--geonames", str(gn)]

    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"rebuild failed for {sid}:\n{res.stderr}\n{res.stdout}")
    dt = time.perf_counter() - t0
    last = [l for l in res.stdout.splitlines() if "entities=" in l]
    summary = last[-1].strip() if last else ""
    print(f"  [rebuild:{sid}] {dt:.1f}s | {summary}", flush=True)
    return sid, dt


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=ROOT / "data/global")
    parser.add_argument("--shards", required=True, help="Comma-separated shard IDs")
    parser.add_argument("--extra-oa", required=True, action="append", type=Path)
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()

    manifest = json.loads(MANIFEST.read_text())
    by_id = {s["id"]: s for s in manifest["shards"]}
    targets = [by_id[s.strip()] for s in args.shards.split(",") if s.strip()]
    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(rebuild_one, s, args.out, args.extra_oa) for s in targets]
        for f in concurrent.futures.as_completed(futs):
            f.result()
    print(f"[rebuild] rebuilt {len(targets)} shards in {time.perf_counter()-t0:.1f}s", flush=True)


if __name__ == "__main__":
    main()
