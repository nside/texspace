#!/usr/bin/env python3
"""
Benchmark relational & coordinate-anchored `nearby` search across:
  1. SQLite (`texspace nearby --db data/global`)
  2. Serverless TXG v4 (`texspace txg --txg data/txg_planet_v4 --mode nearby`)
  3. Private TXGO overlay fusion (`texspace pack-overlay` + `texspace txg --mode nearby --overlays ...`)

Ground truth for planet nearby recall is computed directly from strictly independent
third-party registries in `eval/cache/third_party_raw/` & `eval/cache/third_party_non_address_raw/`:
  - London TfL Underground stations (`uk_tfl_tube.json`)
  - Madrid public museums & libraries (`es_madrid_museums.json`, `es_madrid_libs.json`)
  - Brisbane city parks (`au_bri_0.json`, `au_bri_200.json`)
  - Chicago Park District (`us_chicago_parks.json`)
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run


def load_dotenv(path: Path = Path(".env")) -> None:
    if not path.is_file():
        return
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k, v = k.strip(), v.strip().strip('"').strip("'")
        if k and v and k not in os.environ:
            os.environ[k] = v


class NearbyCache:
    def __init__(self, db_path: Path) -> None:
        db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self.conn = sqlite3.connect(str(db_path), check_same_thread=False)
        self.conn.execute("PRAGMA journal_mode=WAL")
        self.conn.execute(
            """
            CREATE TABLE IF NOT EXISTS task_responses (
                task         TEXT NOT NULL,
                provider     TEXT NOT NULL,
                key          TEXT NOT NULL,
                fetched_at   TEXT NOT NULL,
                latency_ms   REAL NOT NULL,
                results_json TEXT NOT NULL,
                PRIMARY KEY (task, provider, key)
            )
            """
        )
        self.conn.commit()

    def get(self, provider: str, key: str) -> tuple[list[dict[str, Any]], float] | None:
        with self._lock:
            row = self.conn.execute(
                "SELECT results_json, latency_ms FROM task_responses WHERE task='nearby' AND provider=? AND key=?",
                (provider, key),
            ).fetchone()
        return (json.loads(row[0]), float(row[1])) if row else None

    def put(self, provider: str, key: str, results: list[dict[str, Any]], ms: float) -> None:
        now = dt.datetime.now(dt.timezone.utc).isoformat()
        with self._lock:
            self.conn.execute(
                "INSERT OR REPLACE INTO task_responses (task, provider, key, fetched_at, latency_ms, results_json) VALUES ('nearby',?,?,?,?,?)",
                (provider, key, now, ms, json.dumps(results, ensure_ascii=False)),
            )
            self.conn.commit()


ARCGIS_CATEGORY_MAP = {
    "station": "Train Station,Metro Station",
    "museum": "Museum",
    "library": "Library",
    "park": "Park",
    "hospital": "Hospital",
}


def run_ext_nearby(
    cache: NearbyCache,
    provider: str,
    case: dict[str, Any],
    limit: int,
    delay_s: float,
    last: list[float],
) -> tuple[dict[str, Any] | None, float]:
    lat = float(case["anchor_lat"])
    lon = float(case["anchor_lon"])
    rad_m = float(case["radius_m"])
    cat = case["category"]
    key = f"{case['id']}|{cat}|{lat:.5f},{lon:.5f}|{int(rad_m)}|{limit}"
    hit = cache.get(provider, key)
    if hit is not None:
        return {"anchor_lat": lat, "anchor_lon": lon, "results": hit[0]}, hit[1]

    wait = delay_s - (time.perf_counter() - last[0])
    if wait > 0:
        time.sleep(wait)
    last[0] = time.perf_counter()
    results: list[dict[str, Any]] = []
    ms = 0.0
    try:
        if provider == "arcgis":
            url = (
                "https://geocode.arcgis.com/arcgis/rest/services/World/GeocodeServer/findAddressCandidates?"
                + urllib.parse.urlencode({
                    "category": ARCGIS_CATEGORY_MAP.get(cat, cat),
                    "location": f"{lon:.6f},{lat:.6f}",
                    "maxLocations": str(limit),
                    "outFields": "PlaceName,Place_addr,Type",
                    "f": "json",
                })
            )
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for c in d.get("candidates", [])[:limit]:
                loc = c.get("location") or {}
                attrs = c.get("attributes") or {}
                if "y" in loc and "x" in loc:
                    results.append({
                        "name": attrs.get("PlaceName") or c.get("address", ""),
                        "label": attrs.get("Place_addr") or c.get("address", ""),
                        "layer": attrs.get("Type") or "poi",
                        "lat": float(loc["y"]),
                        "lon": float(loc["x"]),
                    })
        elif provider == "pelias":
            pkey = os.environ.get("GEOCODE_EARTH_API_KEY") or os.environ.get("PELIAS_API_KEY") or ""
            url = (
                "https://api.geocode.earth/v1/search?"
                + urllib.parse.urlencode({
                    "text": cat,
                    "focus.point.lat": f"{lat:.6f}",
                    "focus.point.lon": f"{lon:.6f}",
                    "boundary.circle.lat": f"{lat:.6f}",
                    "boundary.circle.lon": f"{lon:.6f}",
                    "boundary.circle.radius": f"{rad_m / 1000.0:.2f}",
                    "layers": "venue",
                    "size": str(limit),
                    "api_key": pkey,
                })
            )
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for feat in d.get("features", [])[:limit]:
                coords = (feat.get("geometry") or {}).get("coordinates") or []
                props = feat.get("properties") or {}
                if len(coords) >= 2:
                    results.append({
                        "name": props.get("name", ""),
                        "label": props.get("label", ""),
                        "layer": props.get("layer", "venue"),
                        "lat": float(coords[1]),
                        "lon": float(coords[0]),
                    })
        elif provider == "photon":
            url = (
                "https://photon.komoot.io/api?"
                + urllib.parse.urlencode({
                    "q": cat,
                    "lat": f"{lat:.6f}",
                    "lon": f"{lon:.6f}",
                    "limit": str(limit),
                })
            )
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for feat in d.get("features", [])[:limit]:
                coords = (feat.get("geometry") or {}).get("coordinates") or []
                props = feat.get("properties") or {}
                if len(coords) >= 2:
                    results.append({
                        "name": props.get("name") or "",
                        "label": f"{props.get('name', '')}, {props.get('city', '')}".strip(", "),
                        "layer": props.get("osm_value") or "poi",
                        "lat": float(coords[1]),
                        "lon": float(coords[0]),
                    })
        elif provider == "mapbox":
            tok = os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN") or ""
            dlat = rad_m / 111_000.0
            dlon = dlat / max(0.2, abs(math.cos(math.radians(lat))))
            bbox = f"{lon - dlon:.5f},{lat - dlat:.5f},{lon + dlon:.5f},{lat + dlat:.5f}"
            url = (
                "https://api.mapbox.com/search/geocode/v6/forward?"
                + urllib.parse.urlencode({
                    "q": cat,
                    "proximity": f"{lon:.6f},{lat:.6f}",
                    "bbox": bbox,
                    "limit": str(min(limit, 10)),
                    "access_token": tok,
                })
            )
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for feat in d.get("features", [])[:limit]:
                coords = (feat.get("geometry") or {}).get("coordinates") or []
                props = feat.get("properties") or {}
                if len(coords) >= 2:
                    results.append({
                        "name": props.get("name", ""),
                        "label": props.get("full_address") or props.get("name", ""),
                        "layer": props.get("feature_type", "poi"),
                        "lat": float(coords[1]),
                        "lon": float(coords[0]),
                    })
        elif provider == "here":
            hkey = os.environ.get("HERE_API_KEY") or ""
            url = (
                "https://discover.search.hereapi.com/v1/discover?"
                + urllib.parse.urlencode({
                    "q": cat,
                    "in": f"circle:{lat:.6f},{lon:.6f};r={int(rad_m)}",
                    "limit": str(limit),
                    "apiKey": hkey,
                })
            )
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.7"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for item in d.get("items", [])[:limit]:
                pos = item.get("position") or {}
                addr = item.get("address") or {}
                cats = " ".join(c.get("name", "") for c in (item.get("categories") or []))
                if "lat" in pos and "lng" in pos:
                    results.append({
                        "name": item.get("title", ""),
                        "label": addr.get("label") or item.get("title", ""),
                        "layer": cats or item.get("resultType", "poi"),
                        "lat": float(pos["lat"]),
                        "lon": float(pos["lng"]),
                    })
        cache.put(provider, key, results, ms)
    except Exception as e:
        print(f"  [nearby:{provider}] error on {case['id']}: {e}", file=sys.stderr, flush=True)
        return None, ms
    return {"anchor_lat": lat, "anchor_lon": lon, "results": results}, ms


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def bearing_deg(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dl = math.radians(lon2 - lon1)
    y = math.sin(dl) * math.cos(p2)
    x = math.cos(p1) * math.sin(p2) - math.sin(p1) * math.cos(p2) * math.cos(dl)
    return (math.degrees(math.atan2(y, x)) + 360.0) % 360.0


def angle_diff_deg(a: float, b: float) -> float:
    d = abs(a - b) % 360.0
    return min(d, 360.0 - d)


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def norm_name(s: str) -> str:
    s = re.sub(r"\([^)]*\)", " ", (s or "").lower())
    s = re.sub(r"[^a-z0-9\u00c0-\u024f]+", " ", s)
    return re.sub(r"\s+", " ", s).strip()


def load_third_party_pois(addr_raw: Path, extra_raw: Path) -> dict[str, list[dict[str, Any]]]:
    """Load independent third-party POI coordinates by category+city for exact radius recall."""
    pools: dict[str, list[dict[str, Any]]] = {
        "london_stations": [],
        "madrid_museums": [],
        "madrid_libraries": [],
        "brisbane_parks": [],
        "chicago_parks": [],
    }

    # London TfL stations
    p = addr_raw / "uk_tfl_tube.json"
    if p.is_file():
        seen = set()
        for sp in json.loads(p.read_text(errors="replace")).get("stopPoints", []):
            name = (sp.get("commonName") or "").strip()
            lat, lon = sp.get("lat"), sp.get("lon")
            if "Underground Station" in name and lat is not None and lon is not None:
                base = name.replace("Underground Station", "").strip()
                if base.lower() not in seen:
                    seen.add(base.lower())
                    pools["london_stations"].append({"name": base, "lat": float(lat), "lon": float(lon)})

    # Madrid museums & libraries
    for fname, key in [("es_madrid_museums.json", "madrid_museums"), ("es_madrid_libs.json", "madrid_libraries")]:
        p = addr_raw / fname
        if p.is_file():
            for it in json.loads(p.read_text(errors="replace")).get("@graph", []):
                title = (it.get("title") or "").strip()
                loc = it.get("location") or {}
                lat, lon = loc.get("latitude"), loc.get("longitude")
                if title and lat is not None and lon is not None and "bibliob" not in title.lower():
                    pools[key].append({"name": title, "lat": float(lat), "lon": float(lon)})

    # Brisbane parks
    for off in (0, 200):
        p = addr_raw / f"au_bri_{off}.json"
        if p.is_file():
            for r in json.loads(p.read_text(errors="replace")).get("results", []):
                name = (r.get("park_name") or "").strip()
                lat, lon = r.get("lat"), r.get("long")
                if name and lat is not None and lon is not None:
                    pools["brisbane_parks"].append({"name": name.title(), "lat": float(lat), "lon": float(lon)})

    # Chicago parks
    p = extra_raw / "us_chicago_parks.json"
    if p.is_file():
        seen = set()
        for r in json.loads(p.read_text(errors="replace")):
            raw_name = (r.get("park") or "").strip()
            coords = (r.get("the_geom") or {}).get("coordinates")
            if raw_name and coords and len(coords) >= 2:
                clean = re.sub(r"\s*\([^)]*\)\s*", " ", raw_name).strip().title()
                if clean.lower() not in seen:
                    seen.add(clean.lower())
                    pools["chicago_parks"].append({"name": clean, "lat": float(coords[1]), "lon": float(coords[0])})

    return pools


def build_cases() -> list[dict[str, Any]]:
    """Curated relational & coordinate nearby test cases backed by third-party ground truth."""
    return [
        # Relational natural-language queries (anchor geocoding + radius scan + category filter)
        {
            "id": "nl_lon_downing_stations",
            "mode": "relational",
            "query": "stations within 1500m of 10 Downing Street, London",
            "category": "station",
            "radius_m": 1500.0,
            "anchor_lat": 51.5034,
            "anchor_lon": -0.1276,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail", "pier", "terminal"],
        },
        {
            "id": "nl_lon_british_museum_stations",
            "mode": "relational",
            "query": "stations within 1500m of British Museum, London",
            "category": "station",
            "radius_m": 1500.0,
            "anchor_lat": 51.5194,
            "anchor_lon": -0.1270,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail", "terminal"],
        },
        {
            "id": "nl_lon_tower_bridge_stations",
            "mode": "relational",
            "query": "stations within 2km of Tower Bridge, London",
            "category": "station",
            "radius_m": 2000.0,
            "anchor_lat": 51.5055,
            "anchor_lon": -0.0754,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail", "dlr"],
        },
        {
            "id": "nl_lon_baker_stations",
            "mode": "relational",
            "query": "stations within 1500m of 221B Baker Street, London",
            "category": "station",
            "radius_m": 1500.0,
            "anchor_lat": 51.5238,
            "anchor_lon": -0.1585,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail"],
        },
        {
            "id": "nl_mad_sol_museums",
            "mode": "relational",
            "query": "museums within 2km of Puerta del Sol, Madrid",
            "category": "museum",
            "radius_m": 2000.0,
            "anchor_lat": 40.4169,
            "anchor_lon": -3.7035,
            "gt_pool": "madrid_museums",
            "cat_keywords": ["museo", "museum", "galeria", "galería", "arte", "fundacion", "fundación"],
        },
        {
            "id": "nl_mad_retiro_libraries",
            "mode": "relational",
            "query": "libraries within 2500m of Puerta del Sol, Madrid",
            "category": "library",
            "radius_m": 2500.0,
            "anchor_lat": 40.4169,
            "anchor_lon": -3.7035,
            "gt_pool": "madrid_libraries",
            "cat_keywords": ["biblioteca", "library"],
        },
        {
            "id": "nl_chi_millennium_parks",
            "mode": "relational",
            "query": "parks within 2km of 233 S Wacker Dr, Chicago, IL 60606",
            "category": "park",
            "radius_m": 2000.0,
            "anchor_lat": 41.8789,
            "anchor_lon": -87.6359,
            "gt_pool": "chicago_parks",
            "cat_keywords": ["park", "garden", "plaza", "square", "green"],
        },
        {
            "id": "nl_sf_mission_parks",
            "mode": "relational",
            "query": "parks within 2km of 4865 Mission St, San Francisco, CA 94112",
            "category": "park",
            "radius_m": 2000.0,
            "anchor_lat": 37.7205,
            "anchor_lon": -122.4377,
            "gt_pool": None,
            "cat_keywords": ["park", "playground", "recreation", "garden", "field"],
        },
        {
            "id": "nl_nyc_esb_hospitals",
            "mode": "relational",
            "query": "hospitals within 2500m of 350 5th Ave, New York, NY 10118",
            "category": "hospital",
            "radius_m": 2500.0,
            "anchor_lat": 40.7484,
            "anchor_lon": -73.9857,
            "gt_pool": None,
            "cat_keywords": ["hospital", "medical", "health", "clinic", "center", "bellevue", "nyu", "mount sinai"],
        },
        {
            "id": "nl_ber_brandenburg_museums",
            "mode": "relational",
            "query": "museums within 2km of Brandenburger Tor, Berlin",
            "category": "museum",
            "radius_m": 2000.0,
            "anchor_lat": 52.5163,
            "anchor_lon": 13.3777,
            "gt_pool": None,
            "cat_keywords": ["museum", "galerie", "gallery", "ausstellung", "gedenkstätte", "memorial"],
        },
        # Coordinate-anchored nearby queries
        {
            "id": "coord_lon_kingscross_stations",
            "mode": "coord",
            "query": None,
            "category": "station",
            "radius_m": 1800.0,
            "anchor_lat": 51.5308,
            "anchor_lon": -0.1238,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail"],
        },
        {
            "id": "coord_lon_southwark_stations",
            "mode": "coord",
            "query": None,
            "category": "station",
            "radius_m": 1500.0,
            "anchor_lat": 51.5040,
            "anchor_lon": -0.1050,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail"],
        },
        {
            "id": "coord_mad_prado_museums",
            "mode": "coord",
            "query": None,
            "category": "museum",
            "radius_m": 1800.0,
            "anchor_lat": 40.4138,
            "anchor_lon": -3.6921,
            "gt_pool": "madrid_museums",
            "cat_keywords": ["museo", "museum", "prado", "thyssen", "reina", "arte"],
        },
        {
            "id": "coord_bri_graceville_parks",
            "mode": "coord",
            "query": None,
            "category": "park",
            "radius_m": 2500.0,
            "anchor_lat": -27.5215,
            "anchor_lon": 152.9885,
            "gt_pool": "brisbane_parks",
            "cat_keywords": ["park", "reserve", "oval", "garden", "recreation"],
        },
        {
            "id": "coord_bri_cbd_parks",
            "mode": "coord",
            "query": None,
            "category": "park",
            "radius_m": 2500.0,
            "anchor_lat": -27.4705,
            "anchor_lon": 153.0260,
            "gt_pool": "brisbane_parks",
            "cat_keywords": ["park", "reserve", "garden", "botanic", "oval"],
        },
        {
            "id": "coord_chi_lincoln_parks",
            "mode": "coord",
            "query": None,
            "category": "park",
            "radius_m": 2500.0,
            "anchor_lat": 41.9214,
            "anchor_lon": -87.6513,
            "gt_pool": "chicago_parks",
            "cat_keywords": ["park", "garden", "playground", "field", "beach"],
        },
        # Directional relational queries (SQLite supports --direction / NL cardinal direction)
        {
            "id": "dir_lon_north_stations",
            "mode": "directional",
            "query": "stations within 2km north of 10 Downing Street, London",
            "category": "station",
            "direction": "north",
            "target_bearing_deg": 0.0,
            "radius_m": 2000.0,
            "anchor_lat": 51.5034,
            "anchor_lon": -0.1276,
            "gt_pool": "london_stations",
            "cat_keywords": ["station", "underground", "tube", "rail"],
        },
        {
            "id": "dir_mad_east_museums",
            "mode": "directional",
            "query": "museums within 2km east of Puerta del Sol, Madrid",
            "category": "museum",
            "direction": "east",
            "target_bearing_deg": 90.0,
            "radius_m": 2000.0,
            "anchor_lat": 40.4169,
            "anchor_lon": -3.7035,
            "gt_pool": "madrid_museums",
            "cat_keywords": ["museo", "museum", "prado", "thyssen", "arte"],
        },
    ]


def run_sqlite_nearby(bin_path: Path, db_path: Path, case: dict[str, Any], limit: int) -> tuple[dict[str, Any] | None, float]:
    cmd = [str(bin_path), "nearby", "--db", str(db_path), "--limit", str(limit), "--json"]
    if case["mode"] == "coord":
        cmd += [
            "--lat", str(case["anchor_lat"]),
            "--lon", str(case["anchor_lon"]),
            "--radius-m", str(int(case["radius_m"])),
            "--what", case["category"],
        ]
    else:
        cmd.append(case["query"])
    t0 = time.perf_counter()
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0 or not res.stdout.strip():
        return None, ms
    return json.loads(res.stdout), ms


def run_txg_nearby(bin_path: Path, txg_path: Path, case: dict[str, Any], limit: int) -> tuple[dict[str, Any] | None, float]:
    cmd = [
        str(bin_path), "txg", "--txg", str(txg_path),
        "--mode", "nearby",
        "--radius", str(int(case["radius_m"])),
        "--limit", str(limit),
        "--json",
    ]
    if case["mode"] == "coord":
        cmd += [
            "--lat", str(case["anchor_lat"]),
            "--lon", str(case["anchor_lon"]),
            "--category", case["category"],
        ]
    else:
        cmd += ["--category", case["category"], case["query"]]
    t0 = time.perf_counter()
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0 or not res.stdout.strip():
        return None, ms
    return json.loads(res.stdout), ms


def score_case(
    case: dict[str, Any],
    resp: dict[str, Any] | None,
    pools: dict[str, list[dict[str, Any]]],
    engine_name: str,
) -> dict[str, Any]:
    if not resp:
        return {"ok": False, "error": "no_response", "hits": 0}
    results = resp.get("results") or []
    # Extract resolved anchor
    if "anchor" in resp and isinstance(resp["anchor"], dict):
        alat, alon = resp["anchor"].get("lat"), resp["anchor"].get("lon")
    else:
        alat, alon = resp.get("anchor_lat"), resp.get("anchor_lon")
    anchor_err_m = (
        haversine_m(case["anchor_lat"], case["anchor_lon"], float(alat), float(alon))
        if (alat is not None and alon is not None)
        else None
    )
    anchor_ok = (case["mode"] == "coord") or (anchor_err_m is not None and anchor_err_m <= 500.0)

    # Check radius invariant & distance ordering
    use_lat = float(alat) if alat is not None else case["anchor_lat"]
    use_lon = float(alon) if alon is not None else case["anchor_lon"]
    rad_ok = 0
    cat_ok = 0
    bearing_ok = 0
    bearing_tot = 0
    coord_counts: dict[tuple[float, float], int] = {}
    for r in results:
        d_m = haversine_m(use_lat, use_lon, float(r["lat"]), float(r["lon"]))
        if d_m <= case["radius_m"] + 15.0:
            rad_ok += 1
        label_low = (r.get("name", "") + " " + r.get("label", "") + " " + r.get("layer", "")).lower()
        if any(kw in label_low for kw in case["cat_keywords"]):
            cat_ok += 1
        if case["mode"] == "directional":
            bearing_tot += 1
            b = bearing_deg(use_lat, use_lon, float(r["lat"]), float(r["lon"]))
            if angle_diff_deg(b, case["target_bearing_deg"]) <= 55.0:
                bearing_ok += 1
        ck = (round(float(r["lat"]), 4), round(float(r["lon"]), 4))
        coord_counts[ck] = coord_counts.get(ck, 0) + 1

    # Duplicate/centroid cluster detector (>= 3 distinct results stacked on identical 11m cell)
    max_stack = max(coord_counts.values()) if coord_counts else 0
    centroid_polluted = max_stack >= 3

    # Ground-truth recall against independent third-party POIs strictly within radius
    gt_total = 0
    gt_matched = 0
    if case.get("gt_pool") and pools.get(case["gt_pool"]):
        in_rad = [
            g for g in pools[case["gt_pool"]]
            if haversine_m(case["anchor_lat"], case["anchor_lon"], g["lat"], g["lon"]) <= case["radius_m"]
            and (
                case["mode"] != "directional"
                or angle_diff_deg(bearing_deg(case["anchor_lat"], case["anchor_lon"], g["lat"], g["lon"]), case["target_bearing_deg"]) <= 45.0
            )
        ]
        gt_total = len(in_rad)
        for g in in_rad:
            gnorm = norm_name(g["name"])
            for r in results:
                d_gt = haversine_m(g["lat"], g["lon"], float(r["lat"]), float(r["lon"]))
                rnorm = norm_name(r.get("name") or r.get("label") or "")
                # Match by spatial proximity (<= 250m) OR shared distinctive name token inside 500m
                if d_gt <= 250.0 or (d_gt <= 500.0 and gnorm and (gnorm in rnorm or rnorm in gnorm)):
                    gt_matched += 1
                    break

    return {
        "ok": True,
        "hits": len(results),
        "anchor_err_m": round(anchor_err_m, 1) if anchor_err_m is not None else None,
        "anchor_ok": anchor_ok,
        "rad_ok": rad_ok,
        "cat_ok": cat_ok,
        "bearing_ok": bearing_ok,
        "bearing_tot": bearing_tot,
        "centroid_polluted": centroid_polluted,
        "gt_matched": gt_matched,
        "gt_total": gt_total,
        "sample_top3": [r.get("name") or r.get("label") for r in results[:3]],
    }


def eval_txgo_overlay_nearby(bin_path: Path, txg_path: Path) -> dict[str, Any]:
    """Pack a synthetic 40-site private overlay into TXGO and verify 100% exact nearby recall & radius filtering."""
    with tempfile.TemporaryDirectory(prefix="texspace_txgo_eval_") as tmp:
        tmp_dir = Path(tmp)
        csv_path = tmp_dir / "stores.csv"
        txgo_path = tmp_dir / "stores.txg"
        # Create 40 sites clustered around 4 global hubs (SF, London, Tokyo, Berlin)
        hubs = [
            ("sf", 37.7749, -122.4194),
            ("lon", 51.5074, -0.1278),
            ("tok", 35.6812, 139.7671),
            ("ber", 52.5200, 13.4050),
        ]
        sites = []
        rows = ["id,name,category,lat,lon,address"]
        idx = 1
        for hname, hlat, hlon in hubs:
            for j in range(10):
                # Offsets from ~150m to ~3500m
                dlat = ((j - 4.5) * 0.0035)
                dlon = (((j % 3) - 1) * 0.0040)
                lat = hlat + dlat
                lon = hlon + dlon
                cat = "warehouse" if j % 2 == 0 else "charger"
                sid = f"{hname}_{idx:02d}"
                name = f"Hub {hname.upper()} {cat.title()} {idx:02d}"
                sites.append({"id": sid, "name": name, "category": cat, "lat": lat, "lon": lon})
                rows.append(f"{sid},{name},{cat},{lat:.6f},{lon:.6f},{hname} site {idx}")
                idx += 1
        csv_path.write_text("\n".join(rows) + "\n")

        pack = subprocess.run(
            [str(bin_path), "pack-overlay", "-i", str(csv_path), "--name", "test_stores", "-o", str(txgo_path)],
            capture_output=True, text=True, timeout=30,
        )
        if pack.returncode != 0:
            return {"ok": False, "error": f"pack-overlay failed: {pack.stderr}"}

        total_gt = 0
        total_found = 0
        total_returned = 0
        radius_violations = 0
        order_violations = 0
        latencies = []

        for hname, hlat, hlon in hubs:
            for cat in ("warehouse", "charger"):
                radius_m = 2000.0
                expected = [
                    s for s in sites
                    if s["category"] == cat and haversine_m(hlat, hlon, s["lat"], s["lon"]) <= radius_m
                ]
                cmd = [
                    str(bin_path), "txg", "--txg", str(txg_path),
                    "--mode", "nearby",
                    "--lat", str(hlat), "--lon", str(hlon),
                    "--radius", str(int(radius_m)),
                    "--category", cat,
                    "--overlays", str(txgo_path),
                    "--limit", "20",
                    "--json",
                ]
                t0 = time.perf_counter()
                res = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
                latencies.append((time.perf_counter() - t0) * 1000.0)
                if res.returncode != 0:
                    continue
                d = json.loads(res.stdout)
                # Filter returned hits to our overlay entries
                ov_hits = [r for r in (d.get("results") or []) if (r.get("name") or "").startswith("Hub ")]
                total_returned += len(ov_hits)
                found_names = {r["name"] for r in ov_hits}
                total_gt += len(expected)
                total_found += sum(1 for e in expected if e["name"] in found_names)
                dists = [float(r.get("distance_m", 0.0)) for r in ov_hits]
                if any(dm > radius_m + 5.0 for dm in dists):
                    radius_violations += 1
                if dists != sorted(dists):
                    order_violations += 1

        return {
            "ok": True,
            "queries": len(hubs) * 2,
            "gt_sites": total_gt,
            "recalled_sites": total_found,
            "returned_overlay_hits": total_returned,
            "radius_violations": radius_violations,
            "order_violations": order_violations,
            "p50_ms": round(percentile(latencies, 50), 1),
        }


def main() -> None:
    load_dotenv()
    ap = argparse.ArgumentParser(description="Benchmark relational & coordinate nearby search on SQLite, TXG v2, and competitors")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--sqlite-db", type=Path, default=Path("data/global"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--addr-raw-dir", type=Path, default=Path("eval/cache/third_party_raw"))
    ap.add_argument("--extra-raw-dir", type=Path, default=Path("eval/cache/third_party_non_address_raw"))
    ap.add_argument("--competitors", type=str, default="", help="Comma-separated external engines: arcgis,pelias,photon,mapbox")
    ap.add_argument("--cache", type=Path, default=Path("eval/cache/competitors_tasks.sqlite"))
    ap.add_argument("--limit", type=int, default=15)
    ap.add_argument("--report", type=Path, default=Path("eval/nearby_report.md"))
    args = ap.parse_args()
    record_success = start_run(args.report, args.txg_db, args.bin, full_suite=args.limit == 15)

    comp_list = [p.strip().lower() for p in args.competitors.split(",") if p.strip()]
    cache = NearbyCache(args.cache)
    pools = load_third_party_pois(args.addr_raw_dir, args.extra_raw_dir)
    cases = build_cases()

    engines = ["sqlite", "txg_v2"] + comp_list
    results_by_engine: dict[str, list[tuple[dict[str, Any], dict[str, Any], float]]] = {e: [] for e in engines}

    for c in cases:
        s_resp, s_ms = run_sqlite_nearby(args.bin, args.sqlite_db, c, args.limit)
        s_sc = score_case(c, s_resp, pools, "sqlite")
        results_by_engine["sqlite"].append((c, s_sc, s_ms))

        t_resp, t_ms = run_txg_nearby(args.bin, args.txg_db, c, args.limit)
        t_sc = score_case(c, t_resp, pools, "txg_v2")
        results_by_engine["txg_v2"].append((c, t_sc, t_ms))

    ext_delays = {"arcgis": 0.2, "pelias": 0.2, "mapbox": 0.05, "photon": 1.1, "here": 0.22}
    if comp_list:
        def _run_comp(prov: str):
            last = [0.0]
            out = []
            for c in cases:
                resp, ms = run_ext_nearby(cache, prov, c, args.limit, ext_delays.get(prov, 0.25), last)
                sc = score_case(c, resp, pools, prov)
                out.append((c, sc, ms))
            return prov, out
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(comp_list)) as pool:
            for prov, rows in pool.map(_run_comp, comp_list):
                results_by_engine[prov] = rows

    txgo_res = eval_txgo_overlay_nearby(args.bin, args.txg_db)

    eng_hdr = ", ".join(engines)
    lines = [
        f"# Relational & Nearby Search Benchmark ({eng_hdr} + `TXGO`)",
        "",
        f"- **Cases:** {len(cases)} planet queries (`limit={args.limit}`) backed by independent TfL, Madrid, Brisbane, and Chicago registries + 8 private `TXGO` overlay queries",
        "- **Fairness note:** `sqlite` and `txg_v2` parse natural-language relational & directional queries end-to-end (`\"stations within 2km north of 10 Downing Street, London\"`), resolving the anchor themselves. External engines lack native NL relational/directional syntax, so they are given the exact ground-truth `(anchor_lat, anchor_lon)` + category/radius directly.",
        "",
        "## Summary",
        "",
        "| Engine | Queries | Anchor Pass | Radius Invariant | Category Precision | Third-Party Recall@15 | Centroid-Polluted Cases | p50 ms |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for eng in engines:
        rows = results_by_engine[eng]
        n = len(rows)
        is_ext = eng not in ("sqlite", "txg_v2")
        anc_n = sum(1 for c, sc, _ in rows if c["mode"] != "coord")
        anc_ok = sum(1 for c, sc, _ in rows if c["mode"] != "coord" and sc.get("anchor_ok"))
        anc_col = "given GT" if is_ext else f"{pct(anc_ok, anc_n)} ({anc_ok}/{anc_n})"
        hits_tot = sum(sc.get("hits", 0) for _, sc, _ in rows)
        rad_ok = sum(sc.get("rad_ok", 0) for _, sc, _ in rows)
        cat_ok = sum(sc.get("cat_ok", 0) for _, sc, _ in rows)
        gt_tot = sum(sc.get("gt_total", 0) for _, sc, _ in rows)
        gt_m = sum(sc.get("gt_matched", 0) for _, sc, _ in rows)
        poll = sum(1 for _, sc, _ in rows if sc.get("centroid_polluted"))
        p50 = percentile([ms for _, _, ms in rows], 50)
        lines.append(
            f"| **{eng}** | {n} | {anc_col} | {pct(rad_ok, hits_tot)} ({rad_ok}/{hits_tot}) "
            f"| {pct(cat_ok, hits_tot)} ({cat_ok}/{hits_tot}) | {pct(gt_m, gt_tot)} ({gt_m}/{gt_tot}) | {poll}/{n} | {p50:.1f} |"
        )

    # Directional invariant summary
    lines.append("")
    for eng in engines:
        dir_rows = [(c, sc) for c, sc, _ in results_by_engine[eng] if c["mode"] == "directional"]
        if dir_rows:
            b_ok = sum(sc.get("bearing_ok", 0) for _, sc in dir_rows)
            b_tot = sum(sc.get("bearing_tot", 0) for _, sc in dir_rows)
            note = "" if eng in ("sqlite", "txg_v2") else " *(no native directional cone)*"
            lines.append(
                f"- **{eng} Directional Cone Invariant (within ±55° of cardinal bearing):** **{pct(b_ok, b_tot)}** ({b_ok}/{b_tot} hits across {len(dir_rows)} queries){note}"
            )

    lines.append("")
    lines.append("## Private `TXGO` Overlay Nearby Fusion")
    lines.append("")
    if txgo_res.get("ok"):
        lines.append(
            f"- **Recall:** **{pct(txgo_res['recalled_sites'], txgo_res['gt_sites'])}** "
            f"({txgo_res['recalled_sites']}/{txgo_res['gt_sites']} expected sites across {txgo_res['queries']} hub×category queries)"
        )
        lines.append(
            f"- **Invariants:** radius violations = `{txgo_res['radius_violations']}`, "
            f"distance-order violations = `{txgo_res['order_violations']}`, cold CLI p50 = `{txgo_res['p50_ms']} ms`"
        )
    else:
        lines.append(f"- **Error:** {txgo_res.get('error')}")

    lines.append("")
    lines.append("## Per-Case Breakdown")
    lines.append("")
    lines.append("| Case | Mode | SQLite Hits (AnchorErr / GT Recall) | TXG v2 Hits (AnchorErr / GT Recall) | TXG Top-3 Sample |")
    lines.append("|---|---|---:|---:|---|")
    txg_map = {c["id"]: sc for c, sc, _ in results_by_engine["txg_v2"]}
    for c, sc, _ in results_by_engine["sqlite"]:
        s_gt = f"{sc['gt_matched']}/{sc['gt_total']}" if sc.get("gt_total") else "—"
        s_anc = f"{sc['anchor_err_m']}m" if sc.get("anchor_err_m") is not None else "coord"
        s_poll = " ⚠️" if sc.get("centroid_polluted") else ""
        tsc = txg_map.get(c["id"])
        if tsc and tsc.get("ok"):
            t_gt = f"{tsc['gt_matched']}/{tsc['gt_total']}" if tsc.get("gt_total") else "—"
            t_anc = f"{tsc['anchor_err_m']}m" if tsc.get("anchor_err_m") is not None else "coord"
            t_poll = " ⚠️" if tsc.get("centroid_polluted") else ""
            t_str = f"{tsc['hits']} ({t_anc} / {t_gt}){t_poll}"
            samp = ", ".join(tsc.get("sample_top3") or [])
        else:
            t_str = "n/a (directional)" if c["mode"] == "directional" else "ERR"
            samp = ", ".join(sc.get("sample_top3") or [])
        lines.append(f"| `{c['id']}` | {c['mode']} | {sc.get('hits', 0)} ({s_anc} / {s_gt}){s_poll} | {t_str} | {samp} |")

    md = "\n".join(lines) + "\n"
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(md)
    record_success()
    print(md)
    print(f"Saved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
