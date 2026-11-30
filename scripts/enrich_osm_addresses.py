#!/usr/bin/env python3
"""
Download Geofabrik OSM `.osm.pbf` extracts for sparse-Overture regions (e.g. Taiwan, Romania,
Bulgaria, Ukraine, China, Germany), extract `addr:housenumber` + `addr:street` rooftop points
via `texspace extract-osm-addresses`, and rebuild the target global shards in parallel.

Cached downloads live under `data/global/staging/_osm_pbf/` and are never deleted.

Examples:
  # 1. Download Geofabrik PBF extracts
  python3 scripts/enrich_osm_addresses.py --regions taiwan,romania,bulgaria --download-only

  # 2. Extract rooftops & rebuild shards + router.db (fully offline)
  python3 scripts/enrich_osm_addresses.py --regions taiwan,romania,bulgaria --build-only
"""

from __future__ import annotations

import argparse
import subprocess
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"

# Map logical region name -> (Geofabrik URL, target texspace shard IDs)
REGION_CATALOG: dict[str, tuple[str, list[str]]] = {
    "taiwan": (
        "https://download.geofabrik.de/asia/taiwan-latest.osm.pbf",
        ["tw_hk_mo"],
    ),
    "romania": (
        "https://download.geofabrik.de/europe/romania-latest.osm.pbf",
        ["eu_east"],
    ),
    "bulgaria": (
        "https://download.geofabrik.de/europe/bulgaria-latest.osm.pbf",
        ["eu_east"],
    ),
    "ukraine": (
        "https://download.geofabrik.de/europe/ukraine-latest.osm.pbf",
        ["eu_east"],
    ),
    "china": (
        "https://download.geofabrik.de/asia/china-latest.osm.pbf",
        ["cn_north", "cn_east", "cn_south", "cn_west"],
    ),
}


def download_pbf(url: str, dest: Path, force: bool = False) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not force and dest.exists() and dest.stat().st_size > 1_000_000:
        print(f"[cache] {dest} ({dest.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return dest
    tmp = dest.with_suffix(".pbf.tmp")
    t0 = time.perf_counter()
    print(f"[download] {url} -> {dest} ...", flush=True)
    req = urllib.request.Request(url, headers={"User-Agent": "texspace-osm-enrich/1.0"})
    with urllib.request.urlopen(req, timeout=300) as resp, open(tmp, "wb") as out:
        while True:
            chunk = resp.read(1 << 20)
            if not chunk:
                break
            out.write(chunk)
    tmp.replace(dest)
    print(
        f"[download] saved {dest.name} ({dest.stat().st_size / (1024*1024):.1f} MB) in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )
    return dest


def main() -> None:
    parser = argparse.ArgumentParser(description="Enrich sparse-Overture shards with Geofabrik OSM rooftop addresses")
    parser.add_argument("--regions", required=True, help=f"Comma-separated regions ({', '.join(REGION_CATALOG)})")
    parser.add_argument("--out", type=Path, default=ROOT / "data/global")
    parser.add_argument("--download-only", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--force", action="store_true")
    parser.add_argument("--skip-router", action="store_true")
    args = parser.parse_args()

    regions = [r.strip().lower() for r in args.regions.split(",") if r.strip()]
    for r in regions:
        if r not in REGION_CATALOG:
            raise SystemExit(f"Unknown region {r!r}; valid: {', '.join(REGION_CATALOG)}")

    pbf_dir = args.out / "staging" / "_osm_pbf"
    pbf_dir.mkdir(parents=True, exist_ok=True)

    pbf_paths: dict[str, Path] = {}
    if not args.build_only:
        for r in regions:
            url, _ = REGION_CATALOG[r]
            pbf_paths[r] = download_pbf(url, pbf_dir / f"{r}-latest.osm.pbf", force=args.force)
    else:
        for r in regions:
            p = pbf_dir / f"{r}-latest.osm.pbf"
            if not p.exists():
                raise SystemExit(f"Missing cached PBF {p}; run with --download-only first.")
            pbf_paths[r] = p

    if args.download_only:
        return

    if not TEXSPACE_BIN.exists():
        raise SystemExit(f"Missing {TEXSPACE_BIN}; run cargo build --release first.")

    shard_to_csvs: dict[str, list[Path]] = {}
    for r in regions:
        pbf = pbf_paths[r]
        csv_path = pbf_dir / f"{r}_osm_addresses.csv"
        if args.force or not csv_path.exists() or csv_path.stat().st_size < 100:
            t0 = time.perf_counter()
            print(f"[extract] {pbf.name} -> {csv_path.name} ...", flush=True)
            res = subprocess.run(
                [str(TEXSPACE_BIN), "extract-osm-addresses", "--osm", str(pbf), "-o", str(csv_path)],
                check=True,
                text=True,
            )
            _ = res
            print(
                f"[extract] {csv_path.name}: {csv_path.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s",
                flush=True,
            )
        else:
            print(f"[cache] {csv_path} ({csv_path.stat().st_size / (1024*1024):.1f} MB)", flush=True)

        _, target_shards = REGION_CATALOG[r]
        for sid in target_shards:
            shard_to_csvs.setdefault(sid, []).append(csv_path)

    for sid, csvs in shard_to_csvs.items():
        cmd = [
            "python3",
            str(ROOT / "scripts/rebuild_osm_enriched_shards.py"),
            "--out",
            str(args.out),
            "--shards",
            sid,
            "--workers",
            "1",
        ]
        for c in csvs:
            cmd += ["--extra-oa", str(c)]
        subprocess.run(cmd, check=True)

    if not args.skip_router:
        print(f"[router] rebuilding {args.out / 'router.db'} ...", flush=True)
        subprocess.run([str(TEXSPACE_BIN), "build-router", "--dir", str(args.out)], check=True)


if __name__ == "__main__":
    main()
