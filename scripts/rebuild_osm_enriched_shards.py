#!/usr/bin/env python3
"""Losslessly rebuild specific global shards from cached NVMe staging files + ALL `extra_*.csv`
authoritative rooftop feeds (`extra_nad.csv`, `extra_statcan.csv`, `extra_uk_ppd.csv`,
`extra_gnaf.csv`, `extra_cnefe.csv`, `extra_osm.csv`, plus any `--extra-oa` paths).

Before replacing an existing `core.db`, exports any already-merged rooftops from `core.db` into
`staging/<shard>/extra_existing_core.csv` (once) so previously enriched OSM/county addresses are
never lost on subsequent rebuilds!
"""

from __future__ import annotations

import argparse
import concurrent.futures
import csv
import json
import sqlite3
import subprocess
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MANIFEST = ROOT / "config" / "global_shards.json"
TEXSPACE_BIN = ROOT / "target" / "release" / "texspace"


def preserve_existing_core_addresses(sid: str, sdir: Path, core_db: Path) -> Path | None:
    """Snapshot existing rooftops from `core.db` once into `extra_existing_core.csv` when `core.db`
    contains addresses beyond `staging/<sid>/addresses.csv` (e.g. earlier OSM PBF enrichments)."""
    snap = sdir / "extra_existing_core.csv"
    if snap.exists() and snap.stat().st_size > 64:
        return snap
    if not core_db.exists() or core_db.stat().st_size < 4096:
        return None
    base_csv = sdir / "addresses.csv"
    base_lines = sum(1 for _ in open(base_csv, "rb")) - 1 if base_csv.exists() else 0
    con = sqlite3.connect(f"file:{core_db}?mode=ro", uri=True)
    try:
        db_n = con.execute("SELECT COUNT(*) FROM addresses").fetchone()[0]
        if db_n == 0 or (base_lines > 0 and db_n <= base_lines + 500):
            return None
        tmp = snap.with_suffix(".tmp.csv")
        cur = con.execute(
            """
            SELECT a.lon, a.lat, a.housenumber, e.name, COALESCE(a.postcode, '')
            FROM addresses a
            JOIN entities e ON a.street_entity_id = e.entity_id
            WHERE a.housenumber != '' AND e.name != ''
            """
        )
        written = 0
        with open(tmp, "w", newline="", encoding="utf-8") as f:
            w = csv.writer(f)
            w.writerow(["LON", "LAT", "NUMBER", "STREET", "CITY", "POSTCODE"])
            while True:
                rows = cur.fetchmany(50_000)
                if not rows:
                    break
                for lon, lat, hn, st, pc in rows:
                    w.writerow([f"{lon:.6f}", f"{lat:.6f}", hn, st, "", pc])
                    written += 1
        if written > 0:
            tmp.replace(snap)
            print(f"  [preserve:{sid}] exported {written:,} existing core.db rooftops -> {snap.name}", flush=True)
            return snap
        tmp.unlink(missing_ok=True)
        return None
    finally:
        con.close()


def snapshot_parcel_streets(core_db: Path, parcels_db: Path) -> dict[int, tuple[str, float, float]]:
    """Snapshot old `street_entity_id -> (name_lower, lat, lon)` before rebuilding `core.db`
    so an existing `parcels.db` sidecar can be relinked cleanly without re-downloading raw parcels."""
    if not core_db.exists() or not parcels_db.exists():
        return {}
    pcon = sqlite3.connect(f"file:{parcels_db}?mode=ro", uri=True)
    try:
        old_ids = [
            r[0]
            for r in pcon.execute(
                "SELECT DISTINCT street_entity_id FROM parcels WHERE street_entity_id IS NOT NULL"
            )
        ]
    finally:
        pcon.close()
    if not old_ids:
        return {}
    ccon = sqlite3.connect(f"file:{core_db}?mode=ro", uri=True)
    try:
        mapping: dict[int, tuple[str, float, float]] = {}
        for i in range(0, len(old_ids), 5000):
            chunk = old_ids[i : i + 5000]
            placeholders = ",".join("?" for _ in chunk)
            for eid, name, lat, lon in ccon.execute(
                f"SELECT entity_id, name, lat, lon FROM entities WHERE entity_id IN ({placeholders})",
                chunk,
            ):
                mapping[eid] = (name.strip().lower(), float(lat), float(lon))
        return mapping
    finally:
        ccon.close()


def relink_parcels_db(
    sid: str,
    new_core_db: Path,
    parcels_db: Path,
    old_streets: dict[int, tuple[str, float, float]],
) -> None:
    """Remap `parcels.street_entity_id` in-place to match newly assigned street IDs in `core.db`."""
    if not old_streets or not parcels_db.exists():
        return
    t0 = time.perf_counter()
    ccon = sqlite3.connect(f"file:{new_core_db}?mode=ro", uri=True)
    try:
        by_name: dict[str, list[tuple[int, float, float]]] = {}
        for eid, name, lat, lon in ccon.execute(
            "SELECT entity_id, name, lat, lon FROM entities WHERE layer = 9"
        ):
            by_name.setdefault(name.strip().lower(), []).append((eid, float(lat), float(lon)))
    finally:
        ccon.close()

    remap_rows: list[tuple[int, int | None]] = []
    matched = 0
    for old_id, (name_l, olat, olon) in old_streets.items():
        cands = by_name.get(name_l)
        if not cands:
            remap_rows.append((old_id, None))
            continue
        best_id = None
        best_d2 = 0.05 * 0.05  # ~5 km max guard
        for nid, nlat, nlon in cands:
            d2 = (nlat - olat) ** 2 + (nlon - olon) ** 2
            if d2 < best_d2:
                best_d2 = d2
                best_id = nid
        if best_id is not None:
            matched += 1
        remap_rows.append((old_id, best_id))

    pcon = sqlite3.connect(str(parcels_db))
    try:
        pcon.execute("PRAGMA synchronous = OFF;")
        pcon.execute("PRAGMA journal_mode = MEMORY;")
        pcon.execute("CREATE TEMP TABLE _street_remap (old_id INTEGER PRIMARY KEY, new_id INTEGER)")
        pcon.executemany("INSERT INTO _street_remap(old_id, new_id) VALUES (?, ?)", remap_rows)
        pcon.execute(
            """
            UPDATE parcels
            SET street_entity_id = (
                SELECT new_id FROM _street_remap WHERE old_id = parcels.street_entity_id
            )
            WHERE street_entity_id IS NOT NULL
            """
        )
        linked = pcon.execute(
            "SELECT COUNT(*) FROM parcels WHERE street_entity_id IS NOT NULL"
        ).fetchone()[0]
        pcon.execute(
            "INSERT OR REPLACE INTO meta(key, val) VALUES ('parcels_linked', ?)",
            (str(linked),),
        )
        pcon.commit()
    finally:
        pcon.close()
    print(
        f"  [relink-parcels:{sid}] remapped {matched:,}/{len(old_streets):,} streets "
        f"({linked:,} parcels linked) in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )


def rebuild_one(shard: dict, out_root: Path, extra_oa: list[Path]) -> tuple[str, float]:
    sid = shard["id"]
    min_lat, min_lon, max_lat, max_lon = shard["bbox"]
    sdir = out_root / "staging" / sid
    core_db = out_root / "shards" / sid / "core.db"
    parcels_db = out_root / "shards" / sid / "parcels.db"
    t0 = time.perf_counter()

    # Never rely on stale `extra_existing_core.csv` snapshots when another `extra_*.csv` feed
    # (official gov registry or fresh OSM extract) is already on disk; only keep it as a lowest-
    # priority supplement when `addresses.csv` is the ONLY other address CSV in staging (e.g.
    # shards whose earlier OSM PBF enrichment lives solely in `extra_existing_core.csv`).
    base_addr = sdir / "addresses.csv"
    has_other_extra_addrs = any(
        p.stat().st_size > 64 and p.name.lower() != "extra_existing_core.csv"
        for p in sdir.glob("extra_*.csv")
    )
    has_staging_addrs = (base_addr.exists() and base_addr.stat().st_size > 64) or has_other_extra_addrs
    if not has_staging_addrs:
        preserve_existing_core_addresses(sid, sdir, core_db)
    old_parcel_streets = snapshot_parcel_streets(core_db, parcels_db)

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
    for extra_poi in sorted(sdir.glob("extra_osm_pois*.tsv")):
        if extra_poi.stat().st_size > 64:
            cmd += ["--overture-places", str(extra_poi)]
    gn_tsv = sdir / "geonames.tsv"
    if gn_tsv.exists() and gn_tsv.stat().st_size > 0:
        cmd += ["--geonames", str(gn_tsv)]
    # Note: never pass `--wikidata` directly to `texspace build` — `enrich-planet` below merges
    # Wikidata Locality/Neighbourhood prominence onto existing Overture admin polygons instead of
    # inserting duplicate point-only Wikidata admin rows!
    oa_paths: list[Path] = []
    # Overture curated primary rooftops (`addresses.csv`, with postcodes) FIRST (matching HEAD's
    # 14.0m global P50 baseline), then official government registries (`extra_gnaf`, `extra_nad`,
    # `extra_ban`, `extra_cnefe`, `extra_statcan`, `extra_uk_ppd`, `extra_swisstopo`), then
    # `extra_existing_core.csv`, and finally `extra_osm_*.csv` (remember `builder.rs` ALSO puts
    # non-empty postcodes strictly ahead of empty postcodes across all feeds!).
    def oa_priority(p: Path) -> tuple[int, str]:
        nm = p.name.lower()
        if nm == "addresses.csv":
            return (0, nm)
        if nm == "extra_existing_core.csv":
            return (4, nm)
        if nm.startswith("extra_osm"):
            return (3, nm)
        return (1, nm)

    cand_oas: list[Path] = []
    if base_addr.exists() and base_addr.stat().st_size > 64:
        cand_oas.append(base_addr)
    # Countries/shards with complete official national address registries (`G-NAF` in AU and full
    # `NAD` + Overture + parcels in `us_tx`) have clean unit/street separation and authoritative
    # centroids; skip raw OSM address dumps (which introduce campus gate outliers and lot-number
    # mismatches) while still ingesting `extra_osm_pois*.tsv` for POIs.
    skip_raw_osm_addrs = sid.startswith("au_") or sid == "us_tx"
    for p in sorted(sdir.glob("extra_*.csv")):
        nm = p.name.lower()
        if nm == "extra_existing_core.csv" and has_other_extra_addrs:
            continue
        if skip_raw_osm_addrs and nm.startswith("extra_osm"):
            continue
        if p.stat().st_size > 64 and p not in cand_oas:
            cand_oas.append(p)
    # Preserve CA/HI authoritative county feeds if present
    if sid == "us_ca":
        sf = ROOT / "data/subset/oa/us_ca_san_francisco.csv"
        if sf.exists() and sf not in cand_oas:
            cand_oas.append(sf)
    elif sid == "us_hi":
        hi = ROOT / "data/subset/oa/hawaii_county_addresses.csv"
        if hi.exists() and hi not in cand_oas:
            cand_oas.append(hi)
    for oa in extra_oa:
        if oa.exists() and oa.stat().st_size > 64 and oa not in cand_oas:
            cand_oas.append(oa)
    oa_paths = sorted(cand_oas, key=oa_priority)

    for oa in oa_paths:
        cmd += ["--oa", str(oa)]

    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"rebuild failed for {sid}:\n{res.stderr}\n{res.stdout}")
    if old_parcel_streets:
        relink_parcels_db(sid, core_db, parcels_db, old_parcel_streets)
    dt = time.perf_counter() - t0
    last = [l for l in res.stdout.splitlines() if "entities=" in l]
    summary = last[-1].strip() if last else ""
    print(f"  [rebuild:{sid}] {dt:.1f}s ({len(oa_paths)} oa feeds) | {summary}", flush=True)
    return sid, dt


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, default=ROOT / "data/global")
    parser.add_argument("--shards", required=True, help="Comma-separated shard IDs or 'all'")
    parser.add_argument("--extra-oa", default=[], action="append", type=Path)
    parser.add_argument("--workers", type=int, default=4)
    args = parser.parse_args()

    manifest = json.loads(MANIFEST.read_text())
    by_id = {s["id"]: s for s in manifest["shards"]}
    if args.shards.strip().lower() == "all":
        targets = manifest["shards"]
    else:
        targets = [by_id[s.strip()] for s in args.shards.split(",") if s.strip()]
    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = [pool.submit(rebuild_one, s, args.out, args.extra_oa) for s in targets]
        for f in concurrent.futures.as_completed(futs):
            f.result()
    print(f"[rebuild] rebuilt {len(targets)} shards in {time.perf_counter()-t0:.1f}s", flush=True)

    # Always apply Wikidata CC0 city/landmark prominence backfill & Overture multilingual landmarks
    # onto every rebuilt shard so `entities.popularity` & `admin_attrs` stay 100% enriched!
    wd_tsv = args.out / "staging" / "_wikidata_landmarks.tsv"
    ov_ml_tsv = args.out / "staging" / "_global_overture_multilingual_landmarks.tsv"
    if wd_tsv.exists() or ov_ml_tsv.exists():
        ecmd = [
            str(TEXSPACE_BIN),
            "enrich-planet",
            "--dir",
            str(args.out),
            "--shards",
            ",".join(s["id"] for s in targets),
        ]
        if wd_tsv.exists():
            ecmd += ["--wikidata-tsv", str(wd_tsv)]
        if ov_ml_tsv.exists():
            ecmd += ["--overture-places-tsv", str(ov_ml_tsv)]
        print(f"[rebuild] enriching {len(targets)} rebuilt shards with Wikidata + multilingual landmarks...", flush=True)
        subprocess.run(ecmd, check=True)


if __name__ == "__main__":
    main()
