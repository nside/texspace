#!/usr/bin/env python3
"""
Download open-data global cadastral parcel polygon datasets (US, Canada, France), cache raw
archives under `data/global/staging/_parcels/`, convert projected Shapefiles to WGS84 GeoJSONSeq
via local `ogr2ogr` where needed, and build vertically partitioned `parcels.db` sidecars linked
against each shard's `core.db` via `texspace build-parcels`.

Data sources & licenses:
  - NYC MapPLUTO (NYC Dept of City Planning / Bytes of the Big Apple, Open Data) -> `us_ny`
  - Philadelphia DOR Property Parcels (OpenDataPhilly, Open Data) -> `us_pa`
  - Boston Parcels 2025 (Analyze Boston, PDDL Public Domain) -> `us_ma`
  - Vancouver Property Parcel Polygons (City of Vancouver, Open Government Licence) -> `ca_bc`
  - France Cadastre Etalab / DGFiP (Licence Ouverte 2.0) -> `fr_idf`, `fr_east`, `fr_south`,
    `fr_west`, `fr_north`, `fr_center`

Usage:
  # 1. Download all raw cadastral archives (network step)
  python3 scripts/build_parcels.py --targets all --download-only

  # 2. Convert & build `shards/<id>/parcels.db` + rebuild `router.db` (100% offline)
  python3 scripts/build_parcels.py --targets all --build-only
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import shutil
import subprocess
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
USER_AGENT = "Mozilla/5.0 (compatible; texspace-parcels-builder/1.0; +https://texspace.dev)"

# French Etalab Cadastre départements mapped to texspace French shards (major urban metros)
FRANCE_CADASTRE_SHARDS: dict[str, list[str]] = {
    "fr_idf": ["75", "92", "93", "94"],   # Paris + Petite Couronne
    "fr_east": ["69", "67"],              # Lyon + Strasbourg
    "fr_south": ["13", "06", "31"],       # Marseille + Nice + Toulouse
    "fr_west": ["33", "44"],              # Bordeaux + Nantes
    "fr_north": ["59"],                   # Lille
    "fr_center": ["45", "63"],            # Orléans + Clermont-Ferrand
}

ALL_TARGETS = ["us_ny", "us_pa", "us_ma", "ca_bc", *FRANCE_CADASTRE_SHARDS.keys()]


def download_file(url: str, dest: Path, force: bool = False, min_bytes: int = 10_000) -> bool:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not force and dest.exists() and dest.stat().st_size >= min_bytes:
        print(f"[cache]    {dest.name} ({dest.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return True
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    t0 = time.perf_counter()
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:
            if resp.status != 200:
                return False
            with open(tmp, "wb") as out:
                shutil.copyfileobj(resp, out, length=1 << 20)
        if tmp.stat().st_size < min_bytes:
            tmp.unlink(missing_ok=True)
            return False
        tmp.replace(dest)
        print(
            f"[download] {dest.name} ({dest.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)",
            flush=True,
        )
        return True
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        if tmp.exists():
            tmp.unlink(missing_ok=True)
        print(f"[skip]     {url}: {exc}", flush=True)
        return False


def download_target(target: str, cache_dir: Path, force: bool) -> bool:
    tdir = cache_dir / target
    tdir.mkdir(parents=True, exist_ok=True)

    if target == "us_ny":
        dest = tdir / "nyc_mappluto_shp.zip"
        if not force and dest.exists() and dest.stat().st_size > 20_000_000:
            print(f"[cache]    {dest.name} ({dest.stat().st_size / (1024*1024):.1f} MB)", flush=True)
            return True
        # Scrape latest official Shapefile .zip link from NYC Planning MapPLUTO page
        import re
        try:
            req = urllib.request.Request(
                "https://www.nyc.gov/content/planning/pages/resources/datasets/mappluto",
                headers={"User-Agent": USER_AGENT},
            )
            with urllib.request.urlopen(req, timeout=30) as resp:
                html = resp.read().decode("utf-8", "ignore")
            matches = re.findall(r'https://[^"\']+mappluto[^"\']*shp\.zip', html, re.I)
            for url in matches:
                if download_file(url, dest, force=force, min_bytes=20_000_000):
                    return True
        except Exception as exc:
            print(f"[skip]     NYC MapPLUTO page lookup failed: {exc}", flush=True)
        for ver in ("26v2", "26v1", "25v4", "25v3_1", "25v3", "25v2_1", "25v2", "25v1", "24v4", "24v3", "24v2", "24v1"):
            url = f"https://s-media.nyc.gov/agencies/dcp/assets/files/zip/data-tools/bytes/nyc_mappluto_{ver}_shp.zip"
            if download_file(url, dest, force=force, min_bytes=20_000_000):
                return True
        return False

    if target == "us_pa":
        url = "https://hub.arcgis.com/api/v3/datasets/1c57dd1b3ff84449a4b0e3fb29d3cafd_0/downloads/data?format=geojson&spatialRefId=4326&where=1%3D1"
        return download_file(url, tdir / "philadelphia_dor_parcels.geojson", force=force, min_bytes=1_000_000)

    if target == "us_ma":
        url = "https://data.boston.gov/dataset/d0fe512c-80bd-4ed7-8582-c6ec38aedfa0/resource/905e3f0a-1b17-4105-a4dd-c6c3f04690cd/download/parcels_2025_geojson.zip"
        return download_file(url, tdir / "boston_parcels_2025_geojson.zip", force=force, min_bytes=1_000_000)

    if target == "ca_bc":
        url = "https://opendata.vancouver.ca/api/explore/v2.1/catalog/datasets/property-parcel-polygons/exports/geojson"
        return download_file(url, tdir / "vancouver_parcels.geojson", force=force, min_bytes=1_000_000)

    if target in FRANCE_CADASTRE_SHARDS:
        ok_any = False
        for dept in FRANCE_CADASTRE_SHARDS[target]:
            url = f"https://cadastre.data.gouv.fr/data/etalab-cadastre/latest/geojson/departements/{dept}/cadastre-{dept}-parcelles.json.gz"
            if download_file(url, tdir / f"cadastre-{dept}-parcelles.json.gz", force=force, min_bytes=100_000):
                ok_any = True
        return ok_any

    raise ValueError(f"Unknown parcel target {target!r}")


def prepare_inputs(target: str, cache_dir: Path, force: bool) -> list[Path]:
    tdir = cache_dir / target
    if not tdir.exists():
        return []

    if target == "us_ny":
        zpath = tdir / "nyc_mappluto_shp.zip"
        if not zpath.exists():
            return []
        ndjson = tdir / "nyc_mappluto.ndjson"
        if not force and ndjson.exists() and ndjson.stat().st_size > 10_000_000 and ndjson.stat().st_mtime >= zpath.stat().st_mtime:
            return [ndjson]
        shp_dir = tdir / "extracted"
        shp_dir.mkdir(parents=True, exist_ok=True)
        with zipfile.ZipFile(zpath, "r") as zf:
            zf.extractall(shp_dir)
        shps = list(shp_dir.rglob("*.shp"))
        if not shps:
            raise RuntimeError(f"No .shp found inside {zpath}")
        shp = sorted(shps, key=lambda p: p.stat().st_size, reverse=True)[0]
        tmp_out = ndjson.with_suffix(".ndjson.tmp")
        t0 = time.perf_counter()
        print(f"[ogr2ogr] converting {shp.name} -> WGS84 GeoJSONSeq ...", flush=True)
        subprocess.run(
            [
                "ogr2ogr",
                "-f",
                "GeoJSONSeq",
                "-t_srs",
                "EPSG:4326",
                "-select",
                "BBL,Address,ZipCode",
                "-lco",
                "COORDINATE_PRECISION=6",
                "-lco",
                "RS=NO",
                str(tmp_out),
                str(shp),
            ],
            check=True,
        )
        tmp_out.replace(ndjson)
        print(
            f"[ogr2ogr] nyc_mappluto.ndjson ready ({ndjson.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)",
            flush=True,
        )
        return [ndjson]

    if target == "us_ma":
        zpath = tdir / "boston_parcels_2025_geojson.zip"
        if not zpath.exists():
            return []
        existing = list(tdir.glob("*.geojson"))
        if existing and not force:
            return sorted(existing)
        with zipfile.ZipFile(zpath, "r") as zf:
            for member in zf.namelist():
                if member.lower().endswith((".geojson", ".json")):
                    out_p = tdir / Path(member).name
                    with zf.open(member) as src, open(out_p, "wb") as dst:
                        shutil.copyfileobj(src, dst, length=1 << 20)
        return sorted(tdir.glob("*.geojson")) + sorted(tdir.glob("*.json"))

    if target == "us_pa":
        p = tdir / "philadelphia_dor_parcels.geojson"
        return [p] if p.exists() else []

    if target == "ca_bc":
        p = tdir / "vancouver_parcels.geojson"
        return [p] if p.exists() else []

    if target in FRANCE_CADASTRE_SHARDS:
        return sorted(tdir.glob("cadastre-*-parcelles.json.gz"))

    return []


def build_one_shard(target: str, inputs: list[Path], out_root: Path, bbox: list[float] | None) -> None:
    core_db = out_root / "shards" / target / "core.db"
    parcels_db = out_root / "shards" / target / "parcels.db"
    if not core_db.exists():
        print(f"[skip]     missing core.db for {target}", flush=True)
        return
    if not inputs:
        print(f"[skip]     no parcel input files staged for {target}", flush=True)
        return

    cmd = [str(TEXSPACE_BIN), "build-parcels", "--core", str(core_db), "-o", str(parcels_db)]
    for p in inputs:
        cmd += ["--parcels", str(p)]
    if bbox:
        cmd += [f"--bbox={bbox[0]},{bbox[1]},{bbox[2]},{bbox[3]}"]
    t0 = time.perf_counter()
    res = subprocess.run(cmd, check=True, capture_output=True, text=True)
    summary = next((ln for ln in res.stdout.splitlines() if "Built " in ln), res.stdout.strip())
    print(f"[parcels:{target:10s}] {summary} ({time.perf_counter()-t0:.1f}s)", flush=True)


def main() -> None:
    ap = argparse.ArgumentParser(description="Download open cadastral parcels and build shards/<id>/parcels.db")
    ap.add_argument("--targets", default="all", help=f"'all' or comma-separated ({', '.join(ALL_TARGETS)})")
    ap.add_argument("--out", type=Path, default=ROOT / "data/global")
    ap.add_argument("--download-only", action="store_true")
    ap.add_argument("--build-only", action="store_true")
    ap.add_argument("--download-workers", type=int, default=4)
    ap.add_argument("--workers", type=int, default=3)
    ap.add_argument("--force", action="store_true")
    ap.add_argument("--skip-router", action="store_true")
    args = ap.parse_args()

    targets = ALL_TARGETS if args.targets.strip().lower() == "all" else [t.strip() for t in args.targets.split(",") if t.strip()]
    for t in targets:
        if t not in ALL_TARGETS:
            raise SystemExit(f"Unknown parcel target {t!r}; valid: {', '.join(ALL_TARGETS)}")

    cache_dir = args.out / "staging" / "_parcels"
    cache_dir.mkdir(parents=True, exist_ok=True)

    if not args.build_only:
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.download_workers)) as pool:
            futs = {pool.submit(download_target, t, cache_dir, args.force): t for t in targets}
            ok = 0
            for f in concurrent.futures.as_completed(futs):
                if f.result():
                    ok += 1
        print(f"[download] staged parcels for {ok}/{len(targets)} shard targets in {cache_dir}", flush=True)
        if args.download_only:
            return

    if not TEXSPACE_BIN.exists():
        raise SystemExit(f"Missing {TEXSPACE_BIN}; run cargo build --release -p texspace")

    manifest = json.loads(MANIFEST_PATH.read_text())
    bbox_by_id = {s["id"]: s.get("bbox") for s in manifest["shards"]}

    staged_inputs: dict[str, list[Path]] = {}
    for t in targets:
        try:
            inps = prepare_inputs(t, cache_dir, args.force)
            if inps:
                staged_inputs[t] = inps
        except Exception as exc:
            print(f"[warn]     prepare failed for {t}: {exc}", flush=True)

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futs = [
            pool.submit(build_one_shard, t, inps, args.out, bbox_by_id.get(t))
            for t, inps in sorted(staged_inputs.items())
        ]
        for f in concurrent.futures.as_completed(futs):
            f.result()

    if not args.skip_router and staged_inputs:
        print(f"[router] rebuilding {args.out / 'router.db'} ...", flush=True)
        subprocess.run([str(TEXSPACE_BIN), "build-router", "--dir", str(args.out)], check=True)


if __name__ == "__main__":
    main()
