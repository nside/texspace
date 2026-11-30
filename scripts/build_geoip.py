#!/usr/bin/env python3
"""
Download open-data GeoIP datasets (DB-IP City Lite IPv4+IPv6 + IPtoASN IPv4+IPv6),
cache raw archives under `data/global/staging/_geoip/`, and build a compact mmap-backed
offline SQLite `geoip.db` via `texspace build-geoip`.

Data sources & licenses:
  - DB-IP City Lite (CC-BY-4.0, https://db-ip.com/db/download/ip-to-city-lite)
  - IPtoASN Combined TSV (PDDL Public Domain, https://iptoasn.com/)

Usage:
  python3 scripts/build_geoip.py --out data/global/geoip.db
"""

from __future__ import annotations

import argparse
import gzip
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"
USER_AGENT = "texspace-geoip-builder/1.0 (+https://texspace.dev)"


def download_file(url: str, dest: Path) -> bool:
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    try:
        t0 = time.perf_counter()
        with urllib.request.urlopen(req, timeout=60) as resp:
            if resp.status != 200:
                return False
            with open(tmp, "wb") as out:
                shutil.copyfileobj(resp, out, length=1 << 20)
        tmp.replace(dest)
        mb = dest.stat().st_size / (1024 * 1024)
        print(f"[geoip] downloaded {url} -> {dest} ({mb:.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
        return True
    except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError, OSError) as exc:
        if tmp.exists():
            tmp.unlink(missing_ok=True)
        print(f"[geoip] skip {url}: {exc}", flush=True)
        return False


def gunzip_file(src_gz: Path, dst: Path) -> Path:
    if dst.exists() and dst.stat().st_size > 100_000 and dst.stat().st_mtime >= src_gz.stat().st_mtime:
        return dst
    tmp = dst.with_suffix(dst.suffix + ".tmp")
    t0 = time.perf_counter()
    with gzip.open(src_gz, "rb") as fin, open(tmp, "wb") as fout:
        shutil.copyfileobj(fin, fout, length=1 << 20)
    tmp.replace(dst)
    mb = dst.stat().st_size / (1024 * 1024)
    print(f"[geoip] decompressed {src_gz.name} -> {dst.name} ({mb:.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
    return dst


def fetch_dbip_city(cache_dir: Path, force: bool = False) -> tuple[Path, str]:
    existing = sorted(cache_dir.glob("dbip-city-lite-*.csv.gz"), reverse=True)
    if existing and not force:
        gz = existing[0]
        label = f"DB-IP City Lite ({gz.stem.replace('dbip-city-lite-', '').replace('.csv', '')}, CC-BY-4.0)"
        print(f"[geoip] using cached {gz}", flush=True)
        return gunzip_file(gz, gz.with_suffix("")), label

    # Probe latest monthly DB-IP City Lite release (walks backward from current UTC month).
    now = datetime.now(timezone.utc)
    y, m = now.year, now.month
    candidates: list[tuple[int, int]] = []
    for _ in range(24):
        candidates.append((y, m))
        m -= 1
        if m == 0:
            m = 12
            y -= 1

    for yy, mm in candidates:
        tag = f"{yy:04d}-{mm:02d}"
        url = f"https://download.db-ip.com/free/dbip-city-lite-{tag}.csv.gz"
        gz = cache_dir / f"dbip-city-lite-{tag}.csv.gz"
        if download_file(url, gz):
            return gunzip_file(gz, gz.with_suffix("")), f"DB-IP City Lite ({tag}, CC-BY-4.0)"

    # Fallback: sapics/ip-location-db (open mirror on GitHub/jsDelivr)
    fallback_urls = [
        ("https://raw.githubusercontent.com/sapics/ip-location-db/main/dbip-city/dbip-city-ipv4.csv.gz", "dbip-city-ipv4.csv.gz"),
    ]
    for url, fname in fallback_urls:
        gz = cache_dir / fname
        if download_file(url, gz):
            return gunzip_file(gz, gz.with_suffix("")), "DB-IP City Lite (mirror, CC-BY-4.0)"

    raise RuntimeError("failed to download DB-IP City Lite from all endpoints")


def fetch_iptoasn(cache_dir: Path, force: bool = False) -> Path | None:
    gz = cache_dir / "ip2asn-combined.tsv.gz"
    if gz.exists() and gz.stat().st_size > 1_000_000 and not force:
        print(f"[geoip] using cached {gz}", flush=True)
        return gunzip_file(gz, gz.with_suffix(""))
    url = "https://iptoasn.com/data/ip2asn-combined.tsv.gz"
    if download_file(url, gz):
        return gunzip_file(gz, gz.with_suffix(""))
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description="Download open GeoIP datasets and build texspace geoip.db")
    ap.add_argument("--out", type=Path, default=ROOT / "data" / "global" / "geoip.db")
    ap.add_argument("--cache-dir", type=Path, default=ROOT / "data" / "global" / "staging" / "_geoip")
    ap.add_argument("--force", action="store_true", help="Re-download raw GeoIP archives")
    ap.add_argument("--skip-build", action="store_true", help="Only download and decompress raw files")
    args = ap.parse_args()

    args.cache_dir.mkdir(parents=True, exist_ok=True)
    city_csv, city_label = fetch_dbip_city(args.cache_dir, force=args.force)
    asn_tsv = fetch_iptoasn(args.cache_dir, force=args.force)
    source_label = f"{city_label} + IPtoASN (PDDL)" if asn_tsv else city_label

    if args.skip_build:
        print(f"[geoip] staged city={city_csv} asn={asn_tsv}")
        return 0

    if not TEXSPACE_BIN.exists():
        print(f"[geoip] missing release binary {TEXSPACE_BIN}; run `cargo build --release -p texspace`", file=sys.stderr)
        return 1

    cmd = [
        str(TEXSPACE_BIN),
        "build-geoip",
        "--city-csv",
        str(city_csv),
        "--out",
        str(args.out),
        "--source",
        source_label,
    ]
    if asn_tsv:
        cmd.extend(["--asn-tsv", str(asn_tsv)])

    print(f"[geoip] running: {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, check=True)
    mb = args.out.stat().st_size / (1024 * 1024)
    print(f"[geoip] ready: {args.out} ({mb:.1f} MB)", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
