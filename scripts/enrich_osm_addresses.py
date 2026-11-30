#!/usr/bin/env python3
"""
Download Geofabrik OSM `.osm.pbf` extracts for sparse-Overture / zero-rooftop regions worldwide,
extract `addr:housenumber` + (`addr:street` | `addr:place` | `addr:suburb`) rooftop points
via the fast pure-Rust `texspace extract-osm-addresses`, and rebuild target global shards + `router.db`.

Cached downloads live under `data/global/staging/_osm_pbf/` and are never deleted.

Examples:
  # 1. Download Geofabrik PBF extracts for all 20+ sparse/zero-rooftop shards
  python3 scripts/enrich_osm_addresses.py --regions all_sparse --download-only --download-workers 6

  # 2. Extract rooftops & rebuild shards + router.db (100% offline)
  python3 scripts/enrich_osm_addresses.py --regions all_sparse --build-only --workers 4
"""

from __future__ import annotations

import argparse
import concurrent.futures
import subprocess
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"

# Map logical region name -> (Geofabrik URL, target texspace shard IDs)
REGION_CATALOG: dict[str, tuple[str, list[str]]] = {
    # Eastern Europe & Balkans
    "ukraine": ("https://download.geofabrik.de/europe/ukraine-latest.osm.pbf", ["eu_east"]),
    "belarus": ("https://download.geofabrik.de/europe/belarus-latest.osm.pbf", ["eu_east"]),
    "romania": ("https://download.geofabrik.de/europe/romania-latest.osm.pbf", ["eu_balkans"]),
    "bulgaria": ("https://download.geofabrik.de/europe/bulgaria-latest.osm.pbf", ["eu_balkans"]),
    # Russia (split by Federal District for fast parallel download & low peak RAM)
    "ru_central": ("https://download.geofabrik.de/russia/central-fed-district-latest.osm.pbf", ["ru_west"]),
    "ru_northwest": ("https://download.geofabrik.de/russia/northwestern-fed-district-latest.osm.pbf", ["ru_west"]),
    "ru_volga": ("https://download.geofabrik.de/russia/volga-fed-district-latest.osm.pbf", ["ru_west"]),
    "ru_south": ("https://download.geofabrik.de/russia/south-fed-district-latest.osm.pbf", ["ru_west"]),
    "ru_ural": ("https://download.geofabrik.de/russia/ural-fed-district-latest.osm.pbf", ["ru_east"]),
    "ru_siberia": ("https://download.geofabrik.de/russia/siberian-fed-district-latest.osm.pbf", ["ru_east"]),
    "ru_fareast": ("https://download.geofabrik.de/russia/far-eastern-fed-district-latest.osm.pbf", ["ru_east"]),
    # Eastern Mediterranean & Middle East
    "greece": ("https://download.geofabrik.de/europe/greece-latest.osm.pbf", ["tr_gr_cy"]),
    "turkey": ("https://download.geofabrik.de/europe/turkey-latest.osm.pbf", ["tr_gr_cy"]),
    "cyprus": ("https://download.geofabrik.de/europe/cyprus-latest.osm.pbf", ["tr_gr_cy"]),
    "israel": ("https://download.geofabrik.de/asia/israel-and-palestine-latest.osm.pbf", ["il_levant"]),
    "jordan": ("https://download.geofabrik.de/asia/jordan-latest.osm.pbf", ["il_levant"]),
    "lebanon": ("https://download.geofabrik.de/asia/lebanon-latest.osm.pbf", ["il_levant"]),
    "gcc": ("https://download.geofabrik.de/asia/gcc-states-latest.osm.pbf", ["ae_gulf"]),
    # South, Southeast, Central & East Asia
    "india": ("https://download.geofabrik.de/asia/india-latest.osm.pbf", ["in_north", "in_south", "in_east"]),
    "thailand": ("https://download.geofabrik.de/asia/thailand-latest.osm.pbf", ["sea_th_vn"]),
    "vietnam": ("https://download.geofabrik.de/asia/vietnam-latest.osm.pbf", ["sea_th_vn"]),
    "indonesia": ("https://download.geofabrik.de/asia/indonesia-latest.osm.pbf", ["sea_id_ph"]),
    "philippines": ("https://download.geofabrik.de/asia/philippines-latest.osm.pbf", ["sea_id_ph"]),
    "malaysia_singapore": ("https://download.geofabrik.de/asia/malaysia-singapore-brunei-latest.osm.pbf", ["sg_my"]),
    "china": ("https://download.geofabrik.de/asia/china-latest.osm.pbf", ["cn_north", "cn_east", "cn_south", "cn_west"]),
    "taiwan": ("https://download.geofabrik.de/asia/taiwan-latest.osm.pbf", ["tw_hk_mo"]),
    "kazakhstan": ("https://download.geofabrik.de/asia/kazakhstan-latest.osm.pbf", ["asia_central"]),
    "uzbekistan": ("https://download.geofabrik.de/asia/uzbekistan-latest.osm.pbf", ["asia_central"]),
    "georgia": ("https://download.geofabrik.de/europe/georgia-latest.osm.pbf", ["asia_central"]),
    "iran": ("https://download.geofabrik.de/asia/iran-latest.osm.pbf", ["asia_pk_ir"]),
    "pakistan": ("https://download.geofabrik.de/asia/pakistan-latest.osm.pbf", ["asia_pk_ir"]),
    # Africa
    "egypt": ("https://download.geofabrik.de/africa/egypt-latest.osm.pbf", ["af_north"]),
    "morocco": ("https://download.geofabrik.de/africa/morocco-latest.osm.pbf", ["af_north"]),
    "algeria": ("https://download.geofabrik.de/africa/algeria-latest.osm.pbf", ["af_north"]),
    "tunisia": ("https://download.geofabrik.de/africa/tunisia-latest.osm.pbf", ["af_north"]),
    "nigeria": ("https://download.geofabrik.de/africa/nigeria-latest.osm.pbf", ["af_west"]),
    "ghana": ("https://download.geofabrik.de/africa/ghana-latest.osm.pbf", ["af_west"]),
    "kenya": ("https://download.geofabrik.de/africa/kenya-latest.osm.pbf", ["af_east"]),
    "tanzania": ("https://download.geofabrik.de/africa/tanzania-latest.osm.pbf", ["af_east"]),
    "ethiopia": ("https://download.geofabrik.de/africa/ethiopia-latest.osm.pbf", ["af_east"]),
    "south_africa": ("https://download.geofabrik.de/africa/south-africa-latest.osm.pbf", ["za_south_af"]),
    # Central America & Caribbean
    "central_america": ("https://download.geofabrik.de/central-america-latest.osm.pbf", ["latam_central"]),
    "cuba": ("https://download.geofabrik.de/central-america/cuba-latest.osm.pbf", ["latam_central"]),
    "haiti_domrep": ("https://download.geofabrik.de/central-america/haiti-and-domrep-latest.osm.pbf", ["latam_central"]),
    # Sparse US states (filling Overture/NAD county gaps: Philly, Pittsburgh, Detroit, Las Vegas, Atlanta/Cobb, Milwaukee, etc.)
    "us_ga": ("https://download.geofabrik.de/north-america/us/georgia-latest.osm.pbf", ["us_ga"]),
    "us_pa": ("https://download.geofabrik.de/north-america/us/pennsylvania-latest.osm.pbf", ["us_pa"]),
    "us_mi": ("https://download.geofabrik.de/north-america/us/michigan-latest.osm.pbf", ["us_mi"]),
    "us_nv": ("https://download.geofabrik.de/north-america/us/nevada-latest.osm.pbf", ["us_nv"]),
    "us_sc": ("https://download.geofabrik.de/north-america/us/south-carolina-latest.osm.pbf", ["us_sc"]),
    "us_la": ("https://download.geofabrik.de/north-america/us/louisiana-latest.osm.pbf", ["us_la"]),
    "us_mo": ("https://download.geofabrik.de/north-america/us/missouri-latest.osm.pbf", ["us_mo"]),
    "us_wi": ("https://download.geofabrik.de/north-america/us/wisconsin-latest.osm.pbf", ["us_wi"]),
    "us_mn": ("https://download.geofabrik.de/north-america/us/minnesota-latest.osm.pbf", ["us_mn"]),
    "us_nh": ("https://download.geofabrik.de/north-america/us/new-hampshire-latest.osm.pbf", ["us_nh"]),
    "us_sd": ("https://download.geofabrik.de/north-america/us/south-dakota-latest.osm.pbf", ["us_sd"]),
    "us_pr": ("https://download.geofabrik.de/north-america/us/puerto-rico-latest.osm.pbf", ["us_pr"]),
    "us_id": ("https://download.geofabrik.de/north-america/us/idaho-latest.osm.pbf", ["us_id"]),
    "us_ks": ("https://download.geofabrik.de/north-america/us/kansas-latest.osm.pbf", ["us_ks"]),
    "us_ok": ("https://download.geofabrik.de/north-america/us/oklahoma-latest.osm.pbf", ["us_ok"]),
    # Sparse Western/Central/Northern Europe & Ontario (Bavaria, Sweden/Norway, CZ/SK/HU, Austria, Ontario)
    "de_bayern": ("https://download.geofabrik.de/europe/germany/bayern-latest.osm.pbf", ["de_by"]),
    "sweden": ("https://download.geofabrik.de/europe/sweden-latest.osm.pbf", ["se_no"]),
    "norway": ("https://download.geofabrik.de/europe/norway-latest.osm.pbf", ["se_no"]),
    "czechia": ("https://download.geofabrik.de/europe/czech-republic-latest.osm.pbf", ["cz_sk_hu"]),
    "slovakia": ("https://download.geofabrik.de/europe/slovakia-latest.osm.pbf", ["cz_sk_hu"]),
    "hungary": ("https://download.geofabrik.de/europe/hungary-latest.osm.pbf", ["cz_sk_hu"]),
    "austria": ("https://download.geofabrik.de/europe/austria-latest.osm.pbf", ["at_at"]),
    "ca_ontario": ("https://download.geofabrik.de/north-america/canada/ontario-latest.osm.pbf", ["ca_on"]),
}

PRESETS: dict[str, list[str]] = {
    # Every currently zero-rooftop shard + Ukraine/Belarus + Balkans + SG/MY + South Africa
    "all_sparse": [
        k for k in REGION_CATALOG
        if k not in ("taiwan", "de_bayern", "sweden", "norway", "czechia", "slovakia", "hungary", "austria", "ca_ontario")
        and not k.startswith("us_")
    ],
    # Sparse US states with major Overture/NAD county gaps
    "us_sparse": [
        "us_ga", "us_pa", "us_mi", "us_nv", "us_sc", "us_la", "us_mo",
        "us_wi", "us_mn", "us_nh", "us_sd", "us_pr", "us_id", "us_ks", "us_ok",
    ],
    # Sparse high-volume EU & Canada shards (Bavaria, Sweden/Norway, CZ/SK/HU, Austria, Ontario)
    "eu_ca_sparse": [
        "de_bayern", "sweden", "norway", "czechia", "slovakia", "hungary", "austria", "ca_ontario",
    ],
    # Fast high-yield Wave 1 (Eastern Europe, Russia, Mediterranean, Middle East, India, SEA, Africa, LatAm, China)
    "zero_shards": [
        "ukraine", "belarus", "romania", "bulgaria",
        "ru_central", "ru_northwest", "ru_volga", "ru_south", "ru_ural", "ru_siberia", "ru_fareast",
        "greece", "turkey", "cyprus", "israel", "jordan", "lebanon", "gcc",
        "india", "thailand", "vietnam", "indonesia", "philippines", "china",
        "kazakhstan", "uzbekistan", "georgia", "iran", "pakistan",
        "egypt", "morocco", "algeria", "tunisia", "nigeria", "ghana", "kenya", "tanzania", "ethiopia",
        "central_america", "cuba", "haiti_domrep",
    ],
}


def download_pbf(region: str, url: str, dest: Path, force: bool = False) -> tuple[str, Path | None]:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not force and dest.exists() and dest.stat().st_size > 500_000:
        print(f"[cache] {region:18s} {dest.name} ({dest.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return region, dest
    tmp = dest.with_suffix(".pbf.tmp")
    t0 = time.perf_counter()
    print(f"[download] {region:18s} {url} ...", flush=True)
    req = urllib.request.Request(url, headers={"User-Agent": "texspace-osm-enrich/1.0 (+https://texspace.dev)"})
    try:
        with urllib.request.urlopen(req, timeout=300) as resp, open(tmp, "wb") as out:
            while True:
                chunk = resp.read(1 << 20)
                if not chunk:
                    break
                out.write(chunk)
        tmp.replace(dest)
        print(
            f"[ok]       {region:18s} {dest.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s",
            flush=True,
        )
        return region, dest
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        if tmp.exists():
            tmp.unlink(missing_ok=True)
        print(f"[warn]     {region:18s} download failed ({exc}); skipping", flush=True)
        return region, None


def extract_one(region: str, pbf: Path, csv_path: Path, force: bool) -> tuple[str, Path]:
    if not force and csv_path.exists() and csv_path.stat().st_size > 100 and csv_path.stat().st_mtime >= pbf.stat().st_mtime:
        print(f"[cache] {csv_path.name} ({csv_path.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return region, csv_path
    t0 = time.perf_counter()
    res = subprocess.run(
        [str(TEXSPACE_BIN), "extract-osm-addresses", "--osm", str(pbf), "-o", str(csv_path)],
        check=True,
        capture_output=True,
        text=True,
    )
    summary = next((ln for ln in res.stdout.splitlines() if "Extracted" in ln), res.stdout.strip())
    print(f"[extract:{region:16s}] {summary} ({csv_path.stat().st_size / (1024*1024):.1f} MB, {time.perf_counter()-t0:.1f}s)", flush=True)
    return region, csv_path


def main() -> None:
    parser = argparse.ArgumentParser(description="Enrich sparse-Overture shards with Geofabrik OSM rooftop addresses")
    parser.add_argument(
        "--regions",
        required=True,
        help=f"Comma-separated regions or preset ({', '.join(PRESETS)})",
    )
    parser.add_argument("--out", type=Path, default=ROOT / "data/global")
    parser.add_argument("--download-only", action="store_true")
    parser.add_argument("--build-only", action="store_true")
    parser.add_argument("--download-workers", type=int, default=4)
    parser.add_argument("--extract-workers", type=int, default=2)
    parser.add_argument("--workers", type=int, default=4, help="Parallel shard rebuild workers")
    parser.add_argument("--force", action="store_true")
    parser.add_argument("--skip-router", action="store_true")
    args = parser.parse_args()

    raw_tokens = [r.strip().lower() for r in args.regions.split(",") if r.strip()]
    regions: list[str] = []
    seen: set[str] = set()
    for tok in raw_tokens:
        expanded = PRESETS[tok] if tok in PRESETS else [tok]
        for r in expanded:
            if r not in REGION_CATALOG:
                raise SystemExit(f"Unknown region {r!r}; valid presets: {', '.join(PRESETS)} | regions: {', '.join(REGION_CATALOG)}")
            if r not in seen:
                seen.add(r)
                regions.append(r)

    pbf_dir = args.out / "staging" / "_osm_pbf"
    pbf_dir.mkdir(parents=True, exist_ok=True)

    pbf_paths: dict[str, Path] = {}
    if not args.build_only:
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.download_workers)) as pool:
            futs = [
                pool.submit(download_pbf, r, REGION_CATALOG[r][0], pbf_dir / f"{r}-latest.osm.pbf", args.force)
                for r in regions
            ]
            for f in concurrent.futures.as_completed(futs):
                r, p = f.result()
                if p is not None:
                    pbf_paths[r] = p
    else:
        for r in regions:
            p = pbf_dir / f"{r}-latest.osm.pbf"
            if p.exists() and p.stat().st_size > 500_000:
                pbf_paths[r] = p
            else:
                print(f"[skip] missing cached PBF {p.name}", flush=True)

    if args.download_only:
        print(f"[download] staged {len(pbf_paths)}/{len(regions)} PBF archives in {pbf_dir}", flush=True)
        return

    if not TEXSPACE_BIN.exists():
        raise SystemExit(f"Missing {TEXSPACE_BIN}; run cargo build --release first.")

    # 1. Extract CSVs in parallel (address-only fast path is already multi-threaded internally, so keep extract-workers=2)
    region_csvs: dict[str, Path] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.extract_workers)) as pool:
        futs = [
            pool.submit(extract_one, r, pbf, pbf_dir / f"{r}_osm_addresses.csv", args.force)
            for r, pbf in pbf_paths.items()
        ]
        for f in concurrent.futures.as_completed(futs):
            r, csv_p = f.result()
            region_csvs[r] = csv_p

    shard_to_csvs: dict[str, list[Path]] = {}
    for r, csv_p in region_csvs.items():
        if csv_p.stat().st_size < 100:
            continue
        _, target_shards = REGION_CATALOG[r]
        for sid in target_shards:
            shard_to_csvs.setdefault(sid, []).append(csv_p)

    # 2. Rebuild each affected shard in parallel batches!
    def rebuild_shard(sid: str, csvs: list[Path]) -> None:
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

    t_rb = time.perf_counter()
    print(f"[rebuild] rebuilding {len(shard_to_csvs)} shards with workers={args.workers} ...", flush=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futs = [pool.submit(rebuild_shard, sid, csvs) for sid, csvs in sorted(shard_to_csvs.items())]
        for f in concurrent.futures.as_completed(futs):
            f.result()
    print(f"[rebuild] finished {len(shard_to_csvs)} shards in {time.perf_counter()-t_rb:.1f}s", flush=True)

    if not args.skip_router:
        print(f"[router] rebuilding {args.out / 'router.db'} ...", flush=True)
        subprocess.run([str(TEXSPACE_BIN), "build-router", "--dir", str(args.out)], check=True)


if __name__ == "__main__":
    main()
