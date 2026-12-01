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
import gzip
import json
import shutil
import subprocess
import time
import urllib.error
import urllib.parse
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

# Texas 2026 TxGIO StratMap Land Parcels (major metro counties, Public Domain)
TX_STRATMAP_2026_COUNTIES: dict[str, str] = {
    "48453": "travis",      # Austin
    "48201": "harris",      # Houston
    "48113": "dallas",      # Dallas
    "48029": "bexar",       # San Antonio
    "48439": "tarrant",     # Fort Worth
    "48491": "williamson",  # Round Rock / Pflugerville
    "48085": "collin",      # Plano / Frisco
    "48121": "denton",      # Denton
}
TX_STRATMAP_BASE = "https://data.geographic.texas.gov/1d33dafb-6e9c-40ac-887d-f4577909ed9b/resources"

ALL_TARGETS = ["us_tx", "us_ny", "us_dc", "nl_nl", "us_pa", "us_nc", "us_az", "us_ma", "ca_bc", *FRANCE_CADASTRE_SHARDS.keys()]


def download_arcgis_featureserver(
    base_url: str,
    out_fields: str,
    dest_gz: Path,
    force: bool = False,
    page_size: int = 2000,
    workers: int = 10,
    where: str = "1=1",
) -> bool:
    """Download an entire ArcGIS FeatureServer layer in parallel as WGS84 GeoJSONSeq (.ndjson.gz)."""
    dest_gz.parent.mkdir(parents=True, exist_ok=True)
    if not force and dest_gz.exists() and dest_gz.stat().st_size > 1_000_000:
        print(f"[cache]    {dest_gz.name} ({dest_gz.stat().st_size / (1024*1024):.1f} MB)", flush=True)
        return True

    t0 = time.perf_counter()
    # Query exact objectIds via returnIdsOnly=true (universal across all ArcGIS FeatureServers and
    # skips sparse OID gaps automatically!).
    ids_params = urllib.parse.urlencode({"where": where, "returnIdsOnly": "true", "f": "json"})
    req = urllib.request.Request(f"{base_url}/query?{ids_params}", headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=90) as resp:
        id_doc = json.loads(resp.read().decode("utf-8"))
    oid_field = id_doc.get("objectIdFieldName") or "OBJECTID"
    oids = sorted(id_doc.get("objectIds") or [])
    if not oids:
        return False
    cnt = len(oids)
    ranges = [(oids[i], oids[min(i + page_size - 1, cnt - 1)]) for i in range(0, cnt, page_size)]
    print(f"[arcgis]   {dest_gz.name}: {cnt:,} features across {len(ranges)} OID ranges ({workers} workers)...", flush=True)

    def fetch_range(lo_hi: tuple[int, int]) -> list[str]:
        lo, hi = lo_hi
        q_where = f"{oid_field} >= {lo} AND {oid_field} <= {hi}" if where == "1=1" else f"({where}) AND {oid_field} >= {lo} AND {oid_field} <= {hi}"
        params = urllib.parse.urlencode({
            "where": q_where,
            "outFields": out_fields,
            "outSR": "4326",
            "geometryPrecision": "6",
            "f": "geojson",
        })
        url = f"{base_url}/query?{params}"
        for attempt in range(4):
            try:
                r = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
                with urllib.request.urlopen(r, timeout=90) as resp:
                    doc = json.loads(resp.read().decode("utf-8"))
                feats = doc.get("features") or []
                return [json.dumps(f, separators=(",", ":")) for f in feats]
            except Exception:
                if attempt == 3:
                    return []
                time.sleep(1.0 * (attempt + 1))
        return []

    tmp = dest_gz.with_suffix(".gz.tmp")
    written = 0
    done = 0
    with gzip.open(tmp, "wt", encoding="utf-8", compresslevel=3) as out_f:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
            for lines in pool.map(fetch_range, ranges):
                for ln in lines:
                    out_f.write(ln)
                    out_f.write("\n")
                    written += 1
                done += 1
                if done % 50 == 0 or done == len(ranges):
                    print(
                        f"  [{dest_gz.name}] {done}/{len(ranges)} chunks ({written:,} feats, {time.perf_counter()-t0:.1f}s)",
                        flush=True,
                    )
    if written < 1000:
        tmp.unlink(missing_ok=True)
        return False
    tmp.replace(dest_gz)
    print(
        f"[download] {dest_gz.name}: {written:,} features ({dest_gz.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)",
        flush=True,
    )
    return True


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

    if target == "us_tx":
        ok_any = False
        for fips, cname in TX_STRATMAP_2026_COUNTIES.items():
            url = f"{TX_STRATMAP_BASE}/stratmap26-landparcels_{fips}_lp.zip"
            if download_file(url, tdir / f"tx_{fips}_{cname}.zip", force=force, min_bytes=500_000):
                ok_any = True
        return ok_any

    if target == "us_ny":
        return download_arcgis_featureserver(
            "https://services5.arcgis.com/GfwWNkhOj9bNBqoJ/arcgis/rest/services/MAPPLUTO/FeatureServer/0",
            "BBL,Address,ZipCode",
            tdir / "nyc_mappluto.ndjson.gz",
            force=force,
            page_size=2000,
            workers=12,
        )

    if target == "us_dc":
        return download_arcgis_featureserver(
            "https://maps2.dcgis.dc.gov/dcgis/rest/services/DCGIS_DATA/Property_and_Land_WebMercator/FeatureServer/40",
            "SSL,PREMISEADD,CITYSTZIP",
            tdir / "dc_parcels.ndjson.gz",
            force=force,
            page_size=2000,
            workers=10,
        )

    if target == "nl_nl":
        url = "https://api.pdok.nl/kadaster/brk-kadastrale-kaart/download/v5_0/full/predefined/kadastralekaart-gml-nl-nohist.zip"
        return download_file(url, tdir / "kadastralekaart-gml-nl-nohist.zip", force=force, min_bytes=50_000_000)

    if target == "us_pa":
        return download_arcgis_featureserver(
            "https://services.arcgis.com/fLeGjb7u4uXqeF9q/arcgis/rest/services/DOR_Parcel/FeatureServer/0",
            "basereg,mapreg,addr_std,addr_source",
            tdir / "philadelphia_dor_parcels.ndjson.gz",
            force=force,
            page_size=2000,
            workers=12,
        )

    if target == "us_nc":
        return download_arcgis_featureserver(
            "https://services.nconemap.gov/secure/rest/services/NC1Map_Parcels/FeatureServer/1",
            "parno,siteadd,szip",
            tdir / "nc_metros_parcels.ndjson.gz",
            force=force,
            page_size=2000,
            workers=12,
            where="cntyname IN ('Mecklenburg','Wake','Durham','Guilford','Forsyth')",
        )

    if target == "us_az":
        return download_arcgis_featureserver(
            "https://gis.mcassessor.maricopa.gov/arcgis/rest/services/Parcels/MapServer/0",
            "APN,PHYSICAL_ADDRESS,PHYSICAL_ZIP",
            tdir / "maricopa_parcels.ndjson.gz",
            force=force,
            page_size=1000,
            workers=16,
        )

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

    if target == "us_tx":
        out_files: list[Path] = []
        for zpath in sorted(tdir.glob("tx_*.zip")):
            ext_dir = tdir / f"ext_{zpath.stem}"
            if not ext_dir.exists():
                ext_dir.mkdir(parents=True, exist_ok=True)
                with zipfile.ZipFile(zpath, "r") as zf:
                    zf.extractall(ext_dir)
            # Prefer .shp files (Harris County splits into east/west .shp); only fall back to .gpkg/.gdb if no .shp
            sources = sorted(ext_dir.rglob("*.shp"))
            if not sources:
                sources = sorted(
                    list(ext_dir.rglob("*.gpkg"))
                    + [p for p in ext_dir.rglob("*.gdb") if p.is_dir()]
                )
            if not sources:
                continue
            for idx_src, src_vec in enumerate(sources):
                ndjson = tdir / (f"{zpath.stem}.ndjson" if len(sources) == 1 else f"{zpath.stem}_{idx_src}_{src_vec.stem}.ndjson")
                # Reuse existing legacy single-file output for the largest shapefile (e.g. harris-west)
                legacy = tdir / f"{zpath.stem}.ndjson"
                if (
                    not force
                    and len(sources) > 1
                    and "west" in src_vec.stem.lower()
                    and legacy.exists()
                    and legacy.stat().st_size > 100_000
                    and legacy.stat().st_mtime >= zpath.stat().st_mtime
                    and not ndjson.exists()
                ):
                    out_files.append(legacy)
                    continue
                if not force and ndjson.exists() and ndjson.stat().st_size > 100_000 and ndjson.stat().st_mtime >= zpath.stat().st_mtime:
                    out_files.append(ndjson)
                    continue
                tmp_out = ndjson.with_suffix(".ndjson.tmp")
                t0 = time.perf_counter()
                print(f"[ogr2ogr] converting {zpath.stem} ({src_vec.name}) -> WGS84 GeoJSONSeq ...", flush=True)
                info = subprocess.run(["ogrinfo", "-so", "-al", str(src_vec)], capture_output=True, text=True, check=False).stdout
                keep_candidates = ["Prop_ID", "PROP_ID", "GEO_ID", "situs_addr", "SITUS_ADDR", "situs_num", "SITUS_NUM", "situs_stre", "SITUS_STRE", "situs_zip", "SITUS_ZIP"]
                present = [f for f in keep_candidates if f"{f}:" in info or f"{f} " in info]
                cmd = [
                    "ogr2ogr", "-f", "GeoJSONSeq", "-t_srs", "EPSG:4326",
                    "-lco", "COORDINATE_PRECISION=6", "-lco", "RS=NO",
                ]
                if present:
                    cmd += ["-select", ",".join(present)]
                cmd += [str(tmp_out), str(src_vec)]
                subprocess.run(cmd, check=True)
                tmp_out.replace(ndjson)
                print(f"[ogr2ogr] {ndjson.name} ready ({ndjson.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
                out_files.append(ndjson)
        return out_files

    if target == "us_ny":
        gz = tdir / "nyc_mappluto.ndjson.gz"
        if gz.exists() and gz.stat().st_size > 1_000_000:
            return [gz]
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

    if target == "us_dc":
        gz = tdir / "dc_parcels.ndjson.gz"
        return [gz] if gz.exists() else []

    if target == "nl_nl":
        zpath = tdir / "kadastralekaart-gml-nl-nohist.zip"
        if not zpath.exists():
            return []
        ndjson = tdir / "nl_perceel.ndjson"
        if not force and ndjson.exists() and ndjson.stat().st_size > 50_000_000 and ndjson.stat().st_mtime >= zpath.stat().st_mtime:
            return [ndjson]
        ext_dir = tdir / "extracted_nl"
        ext_dir.mkdir(parents=True, exist_ok=True)
        gmls = list(ext_dir.rglob("*perceel*.gml"))
        if not gmls:
            with zipfile.ZipFile(zpath, "r") as zf:
                for m in zf.namelist():
                    if "perceel" in m.lower() and m.lower().endswith(".gml"):
                        zf.extract(m, ext_dir)
            gmls = list(ext_dir.rglob("*perceel*.gml"))
        if not gmls:
            raise RuntimeError(f"No perceel GML found inside {zpath}")
        gml = sorted(gmls, key=lambda p: p.stat().st_size, reverse=True)[0]
        tmp_out = ndjson.with_suffix(".ndjson.tmp")
        t0 = time.perf_counter()
        print(f"[ogr2ogr] converting {gml.name} -> WGS84 GeoJSONSeq ...", flush=True)
        subprocess.run(
            [
                "ogr2ogr",
                "-f",
                "GeoJSONSeq",
                "-t_srs",
                "EPSG:4326",
                "-lco",
                "COORDINATE_PRECISION=6",
                "-lco",
                "RS=NO",
                "-select",
                "lokaalID,perceelnummer",
                str(tmp_out),
                str(gml),
            ],
            check=True,
        )
        tmp_out.replace(ndjson)
        print(f"[ogr2ogr] nl_perceel.ndjson ready ({ndjson.stat().st_size / (1024*1024):.1f} MB in {time.perf_counter()-t0:.1f}s)", flush=True)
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
        gz = tdir / "philadelphia_dor_parcels.ndjson.gz"
        if gz.exists() and gz.stat().st_size > 1_000_000:
            return [gz]
        p = tdir / "philadelphia_dor_parcels.geojson"
        return [p] if p.exists() else []

    if target == "us_nc":
        gz = tdir / "nc_metros_parcels.ndjson.gz"
        return [gz] if gz.exists() and gz.stat().st_size > 1_000_000 else []

    if target == "us_az":
        gz = tdir / "maricopa_parcels.ndjson.gz"
        return [gz] if gz.exists() and gz.stat().st_size > 1_000_000 else []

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
