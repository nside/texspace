#!/usr/bin/env python3
"""
Download open global IANA timezone boundary polygons (`evansiroky/timezone-boundary-builder`
`timezones-with-oceans`, ODbL-1.0), cache under `data/global/staging/_tz/`, convert &
topology-preserving simplify to TSV (`tzid\twkt`), and build a compact self-contained offline
SQLite `tz.db` (polygons + embedded RFC 8536 IANA TZif v2/v3 rules) via `texspace build-tz`.

Data sources & licenses:
  - timezone-boundary-builder (ODbL-1.0, https://github.com/evansiroky/timezone-boundary-builder)
  - IANA Time Zone Database / TZif rules (Public Domain, https://www.iana.org/time-zones)

Usage:
  python3 scripts/build_tz.py --out data/global/tz.db
  python3 scripts/build_tz.py --download-only
  python3 scripts/build_tz.py --build-only --out data/global/tz.db
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
USER_AGENT = "texspace-tz-builder/1.0 (+https://texspace.dev)"
GITHUB_LATEST_API = "https://api.github.com/repos/evansiroky/timezone-boundary-builder/releases/latest"


def download_file(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=180) as resp:
        if resp.status != 200:
            raise RuntimeError(f"HTTP {resp.status} for {url}")
        with open(tmp, "wb") as out:
            shutil.copyfileobj(resp, out, length=1 << 20)
    tmp.replace(dest)
    mb = dest.stat().st_size / (1024 * 1024)
    print(f"[tz] downloaded {url} -> {dest} ({mb:.1f} MB in {time.perf_counter() - t0:.1f}s)", flush=True)


def fetch_boundaries(cache_dir: Path, force: bool = False) -> tuple[Path, str]:
    cache_dir.mkdir(parents=True, exist_ok=True)
    meta_file = cache_dir / "release_meta.json"
    geojson_path = cache_dir / "combined-with-oceans.geojson"

    if not force and geojson_path.exists() and geojson_path.stat().st_size > 10_000_000:
        tag = "cached"
        if meta_file.exists():
            try:
                tag = json.loads(meta_file.read_text()).get("tag", "cached")
            except Exception:
                pass
        print(f"[tz] using cached {geojson_path} (release {tag})", flush=True)
        return geojson_path, tag

    existing_zips = sorted(cache_dir.glob("timezones-with-oceans-*.geojson.zip"), reverse=True)
    zip_path: Path | None = existing_zips[0] if (existing_zips and not force) else None
    tag = "unknown"

    if zip_path is None:
        req = urllib.request.Request(
            GITHUB_LATEST_API,
            headers={"User-Agent": USER_AGENT, "Accept": "application/vnd.github+json"},
        )
        with urllib.request.urlopen(req, timeout=30) as resp:
            rel = json.loads(resp.read().decode("utf-8"))
        tag = rel.get("tag_name", "latest")
        assets = rel.get("assets", [])
        chosen = None
        for preferred in ("timezones-with-oceans.geojson.zip", "timezones-with-oceans-now.geojson.zip"):
            for a in assets:
                if a.get("name") == preferred:
                    chosen = a
                    break
            if chosen:
                break
        if not chosen:
            raise RuntimeError(f"Could not find timezones-with-oceans.geojson.zip in release {tag}")
        zip_path = cache_dir / f"timezones-with-oceans-{tag}.geojson.zip"
        download_file(chosen["browser_download_url"], zip_path)
        meta_file.write_text(json.dumps({"tag": tag, "asset": chosen["name"], "url": chosen["browser_download_url"]}, indent=2))
    else:
        tag = zip_path.name.replace("timezones-with-oceans-", "").replace(".geojson.zip", "")
        print(f"[tz] using cached archive {zip_path}", flush=True)

    t0 = time.perf_counter()
    with zipfile.ZipFile(zip_path, "r") as zf:
        members = [m for m in zf.namelist() if m.endswith(".geojson") or m.endswith(".json")]
        if not members:
            raise RuntimeError(f"No .geojson entry found in {zip_path}")
        member = members[0]
        tmp_geo = geojson_path.with_suffix(".geojson.tmp")
        with zf.open(member) as src, open(tmp_geo, "wb") as dst:
            shutil.copyfileobj(src, dst, length=1 << 20)
        tmp_geo.replace(geojson_path)
    mb = geojson_path.stat().st_size / (1024 * 1024)
    print(f"[tz] extracted {member} -> {geojson_path} ({mb:.1f} MB in {time.perf_counter() - t0:.1f}s)", flush=True)
    return geojson_path, tag


def _ring_to_wkt(ring: list[list[float]]) -> str:
    return "(" + ", ".join(f"{pt[0]:.5f} {pt[1]:.5f}" for pt in ring) + ")"


def _poly_to_wkt(rings: list[list[list[float]]]) -> str:
    return "(" + ", ".join(_ring_to_wkt(r) for r in rings) + ")"


def export_tsv_python_fallback(geojson_path: Path, tsv_path: Path) -> int:
    t0 = time.perf_counter()
    data = json.loads(geojson_path.read_text(encoding="utf-8"))
    tmp_tsv = tsv_path.with_suffix(".tsv.tmp")
    count = 0
    with open(tmp_tsv, "w", encoding="utf-8") as fout:
        for feat in data.get("features", []):
            tzid = (feat.get("properties") or {}).get("tzid")
            geom = feat.get("geometry") or {}
            gtype = geom.get("type")
            coords = geom.get("coordinates")
            if not tzid or not coords:
                continue
            if gtype == "Polygon":
                wkt = "POLYGON " + _poly_to_wkt(coords)
            elif gtype == "MultiPolygon":
                wkt = "MULTIPOLYGON (" + ", ".join(_poly_to_wkt(p) for p in coords) + ")"
            else:
                continue
            fout.write(f"{tzid}\t{wkt}\n")
            count += 1
    tmp_tsv.replace(tsv_path)
    mb = tsv_path.stat().st_size / (1024 * 1024)
    print(f"[tz] exported {count} timezone geometries via Python JSON -> {tsv_path.name} ({mb:.1f} MB in {time.perf_counter() - t0:.1f}s)", flush=True)
    return count


def main() -> int:
    ap = argparse.ArgumentParser(description="Download IANA timezone boundaries and build texspace tz.db")
    ap.add_argument("--out", type=Path, default=ROOT / "data" / "global" / "tz.db")
    ap.add_argument("--cache-dir", type=Path, default=ROOT / "data" / "global" / "staging" / "_tz")
    ap.add_argument("--zoneinfo", type=Path, default=Path("/usr/share/zoneinfo"))
    ap.add_argument("--simplify", type=float, default=0.001, help="Douglas-Peucker simplification tolerance in degrees inside `texspace build-tz` (0 = full precision, default 0.001 ≈ 110m)")
    ap.add_argument("--force", action="store_true", help="Re-download boundary archive")
    ap.add_argument("--download-only", action="store_true", help="Only download & unzip boundary GeoJSON")
    ap.add_argument("--build-only", action="store_true", help="Build tz.db from already-cached GeoJSON (offline)")
    args = ap.parse_args()

    geojson_path = args.cache_dir / "combined-with-oceans.geojson"
    tag = "cached"
    if args.build_only:
        if not geojson_path.exists():
            print(f"[tz] missing cached {geojson_path}; run with --download-only first", file=sys.stderr)
            return 1
        meta_file = args.cache_dir / "release_meta.json"
        if meta_file.exists():
            try:
                tag = json.loads(meta_file.read_text()).get("tag", "cached")
            except Exception:
                pass
    else:
        geojson_path, tag = fetch_boundaries(args.cache_dir, force=args.force)

    if args.download_only:
        print(f"[tz] staged {geojson_path} (release {tag})")
        return 0

    if not TEXSPACE_BIN.exists():
        print(f"[tz] missing release binary {TEXSPACE_BIN}; run `cargo build --release -p texspace`", file=sys.stderr)
        return 1

    tsv_path = args.cache_dir / "tz_polygons_raw.tsv"
    if args.force or not tsv_path.exists() or tsv_path.stat().st_mtime < geojson_path.stat().st_mtime:
        export_tsv_python_fallback(geojson_path, tsv_path)
    else:
        print(f"[tz] reusing cached {tsv_path}", flush=True)

    source_label = f"timezone-boundary-builder ({tag}, ODbL-1.0) + IANA TZDB (Public Domain)"
    cmd = [
        str(TEXSPACE_BIN),
        "build-tz",
        "--tsv",
        str(tsv_path),
        "--out",
        str(args.out),
        "--source",
        source_label,
        "--simplify",
        str(args.simplify),
    ]
    if args.zoneinfo and args.zoneinfo.is_dir():
        cmd.extend(["--zoneinfo", str(args.zoneinfo)])

    print(f"[tz] running: {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, check=True)
    mb = args.out.stat().st_size / (1024 * 1024)
    print(f"[tz] ready: {args.out} ({mb:.1f} MB)", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
