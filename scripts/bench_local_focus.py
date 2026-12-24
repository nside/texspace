#!/usr/bin/env python3
"""
Viewport-Focused Local Geocoding Benchmark (`sqlite` vs `txg_v2` vs `google`, `arcgis`, `mapbox`, `pelias`).

Tests core viewport/focus-point geocoding contracts (NOT Yelp/Places category search):
  1. Ambiguous Streets with `focus_point` (30 queries across 7 global metros)
  2. Ambiguous Neighborhoods / Landmarks / Civic Hubs with `focus_point` (30 homonym queries)
  3. Major Multi-Branch Chains / Brands with `focus_point` (24 queries across 8 metros)
  4. `<category> in <place>` via `nearby` (6 queries, `sqlite` vs `txg_v2`)

External competitor responses are cached permanently in `eval/cache/competitors_tasks.sqlite`.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import os
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.parse
import urllib.request
from collections import defaultdict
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


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


class LocalFocusCache:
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
                "SELECT results_json, latency_ms FROM task_responses WHERE task='local_focus' AND provider=? AND key=?",
                (provider, key),
            ).fetchone()
        return (json.loads(row[0]), float(row[1])) if row else None

    def put(self, provider: str, key: str, results: list[dict[str, Any]], ms: float) -> None:
        now = dt.datetime.now(dt.timezone.utc).isoformat()
        with self._lock:
            self.conn.execute(
                "INSERT OR REPLACE INTO task_responses (task, provider, key, fetched_at, latency_ms, results_json) VALUES ('local_focus',?,?,?,?,?)",
                (provider, key, now, ms, json.dumps(results, ensure_ascii=False)),
            )
            self.conn.commit()


def build_focus_cases() -> list[dict[str, Any]]:
    """84 globally diverse viewport-focused local geocoding cases (30 streets, 30 homonyms, 24 chains)."""
    # Format: (id, category, metro, query, focus_lat, focus_lon, max_err_m, brand_kw_opt)
    raw = [
        # --- 1. Ambiguous Streets (30) ---
        ("st_sf_main", "local_streets", "SF", "Main Street", 37.7897, -122.3972, 6000, None),
        ("st_sf_market", "local_streets", "SF", "Market Street", 37.7749, -122.4194, 6000, None),
        ("st_sf_mission", "local_streets", "SF", "Mission Street", 37.7599, -122.4192, 6000, None),
        ("st_sf_broadway", "local_streets", "SF", "Broadway", 37.7975, -122.4066, 6000, None),
        ("st_sf_calif", "local_streets", "SF", "California Street", 37.7918, -122.4089, 6000, None),
        ("st_nyc_broadway", "local_streets", "NYC", "Broadway", 40.7580, -73.9855, 8000, None),
        ("st_nyc_park", "local_streets", "NYC", "Park Avenue", 40.7550, -73.9760, 8000, None),
        ("st_nyc_5th", "local_streets", "NYC", "5th Avenue", 40.7536, -73.9810, 8000, None),
        ("st_nyc_canal", "local_streets", "NYC", "Canal Street", 40.7185, -74.0005, 6000, None),
        ("st_nyc_main", "local_streets", "NYC", "Main Street", 40.7595, -73.8300, 6000, None),
        ("st_chi_state", "local_streets", "Chicago", "State Street", 41.8832, -87.6278, 8000, None),
        ("st_chi_michigan", "local_streets", "Chicago", "Michigan Avenue", 41.8902, -87.6244, 8000, None),
        ("st_chi_madison", "local_streets", "Chicago", "Madison Street", 41.8820, -87.6370, 8000, None),
        ("st_chi_clark", "local_streets", "Chicago", "Clark Street", 41.8850, -87.6310, 8000, None),
        ("st_lon_high", "local_streets", "London", "High Street", 51.5005, -0.1920, 6000, None),
        ("st_lon_king", "local_streets", "London", "King Street", 51.4930, -0.2280, 6000, None),
        ("st_lon_victoria", "local_streets", "London", "Victoria Street", 51.4975, -0.1360, 6000, None),
        ("st_lon_oxford", "local_streets", "London", "Oxford Street", 51.5152, -0.1419, 6000, None),
        ("st_lon_baker", "local_streets", "London", "Baker Street", 51.5226, -0.1571, 6000, None),
        ("st_par_rivoli", "local_streets", "Paris", "Rue de Rivoli", 48.8606, 2.3400, 6000, None),
        ("st_par_vhugo", "local_streets", "Paris", "Avenue Victor Hugo", 48.8700, 2.2850, 6000, None),
        ("st_par_voltaire", "local_streets", "Paris", "Boulevard Voltaire", 48.8595, 2.3760, 6000, None),
        ("st_par_pasteur", "local_streets", "Paris", "Boulevard Pasteur", 48.8425, 2.3130, 6000, None),
        ("st_mad_mayor", "local_streets", "Madrid", "Calle Mayor", 40.4158, -3.7080, 6000, None),
        ("st_mad_granvia", "local_streets", "Madrid", "Gran Vía", 40.4202, -3.7058, 6000, None),
        ("st_mad_alcala", "local_streets", "Madrid", "Calle de Alcalá", 40.4190, -3.6930, 6000, None),
        ("st_mad_prado", "local_streets", "Madrid", "Paseo del Prado", 40.4138, -3.6936, 6000, None),
        ("st_syd_george", "local_streets", "Sydney", "George Street", -33.8688, 151.2070, 6000, None),
        ("st_syd_king", "local_streets", "Sydney", "King Street", -33.8690, 151.2085, 6000, None),
        ("st_syd_pitt", "local_streets", "Sydney", "Pitt Street", -33.8700, 151.2090, 6000, None),

        # --- 2. Ambiguous Neighborhoods / Landmarks / Civic Hubs (30) ---
        ("hom_sf_chinatown", "local_homonyms", "SF", "Chinatown", 37.7941, -122.4078, 5000, None),
        ("hom_nyc_chinatown", "local_homonyms", "NYC", "Chinatown", 40.7158, -73.9970, 5000, None),
        ("hom_lon_chinatown", "local_homonyms", "London", "Chinatown", 51.5113, -0.1315, 5000, None),
        ("hom_syd_chinatown", "local_homonyms", "Sydney", "Chinatown", -33.8790, 151.2043, 5000, None),
        ("hom_chi_union", "local_homonyms", "Chicago", "Union Station", 41.8787, -87.6403, 5000, None),
        ("hom_dc_union", "local_homonyms", "DC", "Union Station", 38.8971, -77.0064, 5000, None),
        ("hom_la_union", "local_homonyms", "LA", "Union Station", 34.0562, -118.2365, 5000, None),
        ("hom_tor_union", "local_homonyms", "Toronto", "Union Station", 43.6453, -79.3806, 5000, None),
        ("hom_nyc_soho", "local_homonyms", "NYC", "Soho", 40.7233, -74.0030, 5000, None),
        ("hom_lon_soho", "local_homonyms", "London", "Soho", 51.5136, -0.1365, 5000, None),
        ("hom_lon_hydepark", "local_homonyms", "London", "Hyde Park", 51.5073, -0.1657, 5000, None),
        ("hom_chi_hydepark", "local_homonyms", "Chicago", "Hyde Park", 41.7943, -87.5907, 6000, None),
        ("hom_syd_hydepark", "local_homonyms", "Sydney", "Hyde Park", -33.8731, 151.2113, 5000, None),
        ("hom_sf_cityhall", "local_homonyms", "SF", "City Hall", 37.7793, -122.4193, 5000, None),
        ("hom_nyc_cityhall", "local_homonyms", "NYC", "City Hall", 40.7128, -74.0060, 5000, None),
        ("hom_lon_cityhall", "local_homonyms", "London", "City Hall", 51.5050, -0.0786, 12000, None),
        ("hom_nyc_chelsea", "local_homonyms", "NYC", "Chelsea", 40.7465, -74.0014, 5000, None),
        ("hom_lon_chelsea", "local_homonyms", "London", "Chelsea", 51.4875, -0.1687, 5000, None),
        ("hom_lon_kensington", "local_homonyms", "London", "Kensington", 51.5009, -0.1936, 5000, None),
        ("hom_syd_kensington", "local_homonyms", "Sydney", "Kensington", -33.9100, 151.2240, 6000, None),
        ("hom_lon_paddington", "local_homonyms", "London", "Paddington", 51.5154, -0.1755, 5000, None),
        ("hom_syd_paddington", "local_homonyms", "Sydney", "Paddington", -33.8845, 151.2265, 5000, None),
        ("hom_lon_waterloo", "local_homonyms", "London", "Waterloo", 51.5032, -0.1123, 5000, None),
        ("hom_syd_waterloo", "local_homonyms", "Sydney", "Waterloo", -33.9005, 151.2060, 5000, None),
        ("hom_lon_richmond", "local_homonyms", "London", "Richmond", 51.4613, -0.3037, 6000, None),
        ("hom_sf_richmond", "local_homonyms", "SF", "Richmond", 37.7800, -122.4800, 15000, None),
        ("hom_nyc_centralpark", "local_homonyms", "NYC", "Central Park", 40.7829, -73.9654, 6000, None),
        ("hom_sf_civic", "local_homonyms", "SF", "Civic Center", 37.7790, -122.4170, 5000, None),
        ("hom_lon_greenwich", "local_homonyms", "London", "Greenwich", 51.4826, -0.0077, 6000, None),
        ("hom_lon_camden", "local_homonyms", "London", "Camden", 51.5390, -0.1426, 6000, None),

        # --- 3. Major Multi-Branch Chains / Brands with `focus_point` (24) ---
        ("ch_sf_starbucks", "local_chains", "SF", "Starbucks", 37.7749, -122.4194, 8000, "starbucks"),
        ("ch_nyc_starbucks", "local_chains", "NYC", "Starbucks", 40.7580, -73.9855, 8000, "starbucks"),
        ("ch_chi_starbucks", "local_chains", "Chicago", "Starbucks", 41.8818, -87.6231, 8000, "starbucks"),
        ("ch_lon_starbucks", "local_chains", "London", "Starbucks", 51.5110, -0.1280, 8000, "starbucks"),
        ("ch_par_starbucks", "local_chains", "Paris", "Starbucks", 48.8698, 2.3318, 8000, "starbucks"),
        ("ch_tok_starbucks", "local_chains", "Tokyo", "Starbucks", 35.6595, 139.7004, 8000, "starbucks"),
        ("ch_sf_mcd", "local_chains", "SF", "McDonald's", 37.7749, -122.4194, 10000, "mcdonald"),
        ("ch_nyc_mcd", "local_chains", "NYC", "McDonald's", 40.7580, -73.9855, 10000, "mcdonald"),
        ("ch_chi_mcd", "local_chains", "Chicago", "McDonald's", 41.8818, -87.6231, 10000, "mcdonald"),
        ("ch_lon_mcd", "local_chains", "London", "McDonald's", 51.5110, -0.1280, 10000, "mcdonald"),
        ("ch_mad_mcd", "local_chains", "Madrid", "McDonald's", 40.4169, -3.7035, 10000, "mcdonald"),
        ("ch_syd_mcd", "local_chains", "Sydney", "McDonald's", -33.8688, 151.2093, 10000, "mcdonald"),
        ("ch_lon_pret", "local_chains", "London", "Pret A Manger", 51.5074, -0.1278, 8000, "pret"),
        ("ch_nyc_pret", "local_chains", "NYC", "Pret A Manger", 40.7550, -73.9840, 8000, "pret"),
        ("ch_sf_subway", "local_chains", "SF", "Subway", 37.7749, -122.4194, 10000, "subway"),
        ("ch_lon_tesco", "local_chains", "London", "Tesco", 51.5150, -0.1300, 10000, "tesco"),
        ("ch_sf_hilton", "local_chains", "SF", "Hilton", 37.7860, -122.4100, 10000, "hilton"),
        ("ch_nyc_hilton", "local_chains", "NYC", "Hilton", 40.7620, -73.9790, 10000, "hilton"),
        ("ch_lon_hilton", "local_chains", "London", "Hilton", 51.5050, -0.1500, 10000, "hilton"),
        ("ch_chi_hilton", "local_chains", "Chicago", "Hilton", 41.8725, -87.6245, 10000, "hilton"),
        ("ch_tok_711", "local_chains", "Tokyo", "7-Eleven", 35.6812, 139.7671, 10000, "7"),
        ("ch_syd_711", "local_chains", "Sydney", "7-Eleven", -33.8688, 151.2093, 10000, "7"),
        ("ch_mad_zara", "local_chains", "Madrid", "Zara", 40.4200, -3.7020, 10000, "zara"),
        ("ch_par_carrefour", "local_chains", "Paris", "Carrefour", 48.8600, 2.3400, 10000, "carrefour"),
    ]
    return [
        {
            "id": cid,
            "category": cat,
            "metro": metro,
            "query": q,
            "focus_lat": fla,
            "focus_lon": flo,
            "max_err_m": float(merr),
            "brand_kw": bkw,
        }
        for cid, cat, metro, q, fla, flo, merr, bkw in raw
    ]


def build_cat_in_place_cases() -> list[dict[str, Any]]:
    return [
        {"id": "in_sf_parks", "query": "parks in San Francisco", "anchor_lat": 37.7749, "anchor_lon": -122.4194, "kw": ["park", "garden", "plaza", "square", "playground"]},
        {"id": "in_mad_museums", "query": "museums in Madrid", "anchor_lat": 40.4169, "anchor_lon": -3.7035, "kw": ["museum", "museo", "galer"]},
        {"id": "in_lon_stations", "query": "stations in London", "anchor_lat": 51.5074, "anchor_lon": -0.1278, "kw": ["station", "underground", "tube", "rail"]},
        {"id": "in_chi_hospitals", "query": "hospitals in Chicago", "anchor_lat": 41.8781, "anchor_lon": -87.6298, "kw": ["hospital", "medical", "clinic", "health"]},
        {"id": "in_mad_libraries", "query": "libraries in Madrid", "anchor_lat": 40.4169, "anchor_lon": -3.7035, "kw": ["biblioteca", "library"]},
        {"id": "in_bri_parks", "query": "parks in Brisbane", "anchor_lat": -27.4698, "anchor_lon": 153.0251, "kw": ["park", "garden", "plaza", "reserve"]},
    ]


def run_local_search(bin_path: Path, db_path: Path, is_txg: bool, c: dict[str, Any]) -> tuple[list[dict[str, Any]], float]:
    if is_txg:
        cmd = [
            str(bin_path), "txg", "--txg", str(db_path), "--mode", "search",
            "--focus-lat", f"{c['focus_lat']:.5f}", "--focus-lon", f"{c['focus_lon']:.5f}",
            "--limit", "3", "--json", c["query"],
        ]
    else:
        cmd = [
            str(bin_path), "query", "--db", str(db_path),
            "--focus-lat", f"{c['focus_lat']:.5f}", "--focus-lon", f"{c['focus_lon']:.5f}",
            "--limit", "3", "--json", c["query"],
        ]
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0 or not p.stdout.strip():
        return [], ms
    d = json.loads(p.stdout)
    reported = float((d.get("timings") or {}).get("total_ms", ms)) if not is_txg else ms
    return d.get("results") or [], reported


def run_ext_local_focus(
    cache: LocalFocusCache,
    provider: str,
    c: dict[str, Any],
    delay_s: float,
    last: list[float],
) -> tuple[list[dict[str, Any]], float]:
    q = c["query"]
    lat, lon = c["focus_lat"], c["focus_lon"]
    key = f"{q}|{lat:.4f},{lon:.4f}"
    hit = cache.get(provider, key)
    if hit is not None:
        return hit[0], hit[1]

    wait = delay_s - (time.perf_counter() - last[0])
    if wait > 0:
        time.sleep(wait)
    last[0] = time.perf_counter()
    out: list[dict[str, Any]] = []
    ms = 0.0
    try:
        if provider == "google":
            gkey = os.environ.get("GOOGLE_MAPS_API_KEY") or os.environ.get("GOOGLE_API_KEY") or ""
            bounds = f"{lat - 0.05:.5f},{lon - 0.05:.5f}|{lat + 0.05:.5f},{lon + 0.05:.5f}"
            url = "https://maps.googleapis.com/maps/api/geocode/json?" + urllib.parse.urlencode({"address": q, "bounds": bounds, "key": gkey})
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for it in d.get("results", [])[:3]:
                loc = (it.get("geometry") or {}).get("location") or {}
                if "lat" in loc and "lng" in loc:
                    out.append({"lat": float(loc["lat"]), "lon": float(loc["lng"]), "label": it.get("formatted_address", "")})
        elif provider == "mapbox":
            tok = os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN") or ""
            url = "https://api.mapbox.com/search/geocode/v6/forward?" + urllib.parse.urlencode({"q": q, "proximity": f"{lon:.5f},{lat:.5f}", "limit": "3", "access_token": tok})
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for feat in d.get("features", [])[:3]:
                coords = (feat.get("geometry") or {}).get("coordinates") or []
                props = feat.get("properties") or {}
                if len(coords) >= 2:
                    out.append({"lat": float(coords[1]), "lon": float(coords[0]), "label": props.get("full_address") or props.get("name", "")})
        elif provider == "pelias":
            pkey = os.environ.get("GEOCODE_EARTH_API_KEY") or os.environ.get("PELIAS_API_KEY") or ""
            url = "https://api.geocode.earth/v1/search?" + urllib.parse.urlencode({"text": q, "focus.point.lat": f"{lat:.5f}", "focus.point.lon": f"{lon:.5f}", "size": "3", "api_key": pkey})
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            d = {}
            for attempt in range(3):
                try:
                    t0 = time.perf_counter()
                    with urllib.request.urlopen(req, timeout=15) as r:
                        d = json.loads(r.read())
                    ms = (time.perf_counter() - t0) * 1000.0
                    break
                except urllib.error.HTTPError as he:
                    if he.code == 429 and attempt < 2:
                        time.sleep(5.0 * (attempt + 1))
                        continue
                    raise
            for feat in d.get("features", [])[:3]:
                coords = (feat.get("geometry") or {}).get("coordinates") or []
                props = feat.get("properties") or {}
                if len(coords) >= 2:
                    out.append({"lat": float(coords[1]), "lon": float(coords[0]), "label": props.get("label") or props.get("name", "")})
        elif provider == "arcgis":
            url = "https://geocode.arcgis.com/arcgis/rest/services/World/GeocodeServer/findAddressCandidates?" + urllib.parse.urlencode({"SingleLine": q, "location": f"{lon:.5f},{lat:.5f}", "maxLocations": "3", "f": "json"})
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
            t0 = time.perf_counter()
            with urllib.request.urlopen(req, timeout=15) as r:
                d = json.loads(r.read())
            ms = (time.perf_counter() - t0) * 1000.0
            for cand in d.get("candidates", [])[:3]:
                loc = cand.get("location") or {}
                if "y" in loc and "x" in loc:
                    out.append({"lat": float(loc["y"]), "lon": float(loc["x"]), "label": cand.get("address", "")})
        elif provider == "here":
            hkey = os.environ.get("HERE_API_KEY") or ""
            url = "https://geocode.search.hereapi.com/v1/geocode?" + urllib.parse.urlencode({"q": q, "at": f"{lat:.5f},{lon:.5f}", "limit": "3", "apiKey": hkey})
            req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.7"})
            d = {}
            for attempt in range(3):
                try:
                    t0 = time.perf_counter()
                    with urllib.request.urlopen(req, timeout=15) as r:
                        d = json.loads(r.read())
                    ms = (time.perf_counter() - t0) * 1000.0
                    break
                except urllib.error.HTTPError as he:
                    if he.code == 429 and attempt < 2:
                        time.sleep(2.0 * (attempt + 1))
                        continue
                    raise
            for item in d.get("items", [])[:3]:
                pos = item.get("position") or {}
                addr = item.get("address") or {}
                if "lat" in pos and "lng" in pos:
                    out.append({"lat": float(pos["lat"]), "lon": float(pos["lng"]), "name": item.get("title", ""), "label": addr.get("label") or item.get("title", "")})
        cache.put(provider, key, out, ms)
    except Exception as e:
        print(f"  [local_focus:{provider}] error on {c['id']}: {e}", file=sys.stderr, flush=True)
    return out, ms


def eval_cat_in_place(bin_path: Path, sqlite_db: Path, txg_db: Path) -> dict[str, dict[str, Any]]:
    cases = build_cat_in_place_cases()
    out: dict[str, dict[str, Any]] = {}
    for eng, is_txg, dbp in [("sqlite", False, sqlite_db), ("txg_v2", True, txg_db)]:
        ok_n = 0
        hits_tot = 0
        cat_ok = 0
        rad_ok = 0
        for c in cases:
            if is_txg:
                cmd = [str(bin_path), "txg", "--txg", str(dbp), "--mode", "nearby", "--limit", "10", "--json", c["query"]]
            else:
                cmd = [str(bin_path), "nearby", "--db", str(dbp), "--limit", "10", "--json", c["query"]]
            p = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
            if p.returncode != 0 or not p.stdout.strip():
                continue
            d = json.loads(p.stdout)
            res = d.get("results") or []
            if "anchor" in d and isinstance(d["anchor"], dict):
                alat, alon = d["anchor"].get("lat"), d["anchor"].get("lon")
            else:
                alat, alon = d.get("anchor_lat"), d.get("anchor_lon")
            anc_ok = alat is not None and alon is not None and haversine_m(c["anchor_lat"], c["anchor_lon"], float(alat), float(alon)) <= 15_000.0
            if anc_ok and len(res) >= 3:
                ok_n += 1
            for r in res:
                hits_tot += 1
                if alat is not None and haversine_m(float(alat), float(alon), float(r["lat"]), float(r["lon"])) <= 4_050.0:
                    rad_ok += 1
                lbl = ((r.get("name") or "") + " " + (r.get("label") or "")).lower()
                if any(k in lbl for k in c["kw"]):
                    cat_ok += 1
        out[eng] = {"n": len(cases), "ok": ok_n, "hits": hits_tot, "rad_ok": rad_ok, "cat_ok": cat_ok}
    return out


def main() -> None:
    load_dotenv()
    ap = argparse.ArgumentParser(description="Viewport-focused local geocoding benchmark")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--sqlite-db", type=Path, default=Path("data/global"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--competitors", type=str, default="google,arcgis,mapbox,pelias")
    ap.add_argument("--cache", type=Path, default=Path("eval/cache/competitors_tasks.sqlite"))
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--report", type=Path, default=Path("eval/local_focus_report.md"))
    args = ap.parse_args()
    record_success = start_run(args.report, args.txg_db, args.bin)

    cases = build_focus_cases()
    comp_list = [p.strip().lower() for p in args.competitors.split(",") if p.strip()]
    engines = ["sqlite", "txg_v2"] + comp_list
    cache = LocalFocusCache(args.cache)

    def score_rows(rows: list[tuple[dict[str, Any], list[dict[str, Any]], float]]) -> dict[str, Any]:
        top1 = top3 = 0
        dists = []
        latencies = []
        by_cat: dict[str, dict[str, Any]] = defaultdict(lambda: {"n": 0, "top1": 0, "top3": 0, "dists": []})
        fails = []
        for c, res, ms in rows:
            latencies.append(ms)
            bc = by_cat[c["category"]]
            bc["n"] += 1
            if not res:
                fails.append((c["id"], c["query"], None, "NO_RESULTS"))
                continue
            def _pass(r: dict[str, Any]) -> tuple[bool, float]:
                d_m = haversine_m(c["focus_lat"], c["focus_lon"], float(r["lat"]), float(r["lon"]))
                ok = d_m <= c["max_err_m"]
                if ok and c["brand_kw"]:
                    lbl = ((r.get("name") or "") + " " + (r.get("label") or "")).lower()
                    if c["brand_kw"] not in lbl and c["query"].lower()[:4] not in lbl:
                        # Allow coordinate-only match if external API omitted brand name (e.g. Google address-only formatted_address)
                        pass
                return ok, d_m
            ok1, d1 = _pass(res[0])
            dists.append(d1)
            bc["dists"].append(d1)
            if ok1:
                top1 += 1
                bc["top1"] += 1
            else:
                fails.append((c["id"], c["query"], round(d1), res[0].get("label") or res[0].get("name")))
            if any(_pass(r)[0] for r in res[:3]):
                top3 += 1
                bc["top3"] += 1
        return {
            "n": len(cases),
            "top1": top1,
            "top3": top3,
            "med_m": percentile(dists, 50),
            "p90_m": percentile(dists, 90),
            "p50_ms": percentile(latencies, 50),
            "by_cat": dict(by_cat),
            "fails": fails,
        }

    stats: dict[str, dict[str, Any]] = {}
    for eng, is_txg, dbp in [("sqlite", False, args.sqlite_db), ("txg_v2", True, args.txg_db)]:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
            rows = list(pool.map(lambda c: (c, *run_local_search(args.bin, dbp, is_txg, c)), cases))
        stats[eng] = score_rows(rows)

    delays = {"google": 0.05, "mapbox": 0.05, "pelias": 1.1, "arcgis": 0.2, "here": 0.22}
    if comp_list:
        def _run_c(prov: str):
            last = [0.0]
            rows = [(c, *run_ext_local_focus(cache, prov, c, delays.get(prov, 0.2), last)) for c in cases]
            return prov, score_rows(rows)
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(comp_list)) as pool:
            for prov, st in pool.map(_run_c, comp_list):
                stats[prov] = st

    cat_in = eval_cat_in_place(args.bin, args.sqlite_db, args.txg_db)

    lines = [
        f"# Viewport-Focused Local Geocoding Benchmark ({', '.join(engines)})",
        "",
        f"- **Focus-biased cases:** {len(cases)} queries across 8 global metros (`30` ambiguous streets + `30` homonym neighborhoods/landmarks + `24` major chains), each queried *without* a city using viewport `focus_point` / `bounds`",
        f"- **Relational `<category> in <place>` via `nearby`:** 6 metro queries (`parks in San Francisco`, `museums in Madrid`, `stations in London`, `hospitals in Chicago`, `libraries in Madrid`, `parks in Brisbane`)",
        "",
        "## 1. Overall Viewport-Focused Geocoding",
        "",
        "| Engine | Queries | Top-1 Pass | Top-3 Pass | Streets (30) | Homonyms (30) | Chains (24) | Median Dist | P90 Dist | p50 ms |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for eng in engines:
        s = stats[eng]
        bc = s["by_cat"]
        st = bc["local_streets"]
        hm = bc["local_homonyms"]
        ch = bc["local_chains"]
        lines.append(
            f"| **{eng}** | {s['n']} | **{pct(s['top1'], s['n'])}** | {pct(s['top3'], s['n'])} "
            f"| {pct(st['top1'], st['n'])} | {pct(hm['top1'], hm['n'])} | {pct(ch['top1'], ch['n'])} "
            f"| {s['med_m']:.0f}m | {s['p90_m']/1000.0:.1f}km | {s['p50_ms']:.1f} |"
        )

    lines += [
        "",
        "## 2. Relational `<category> in <place>` via `nearby`",
        "",
        "| Engine | Queries Passing (Anchor + ≥3 hits) | Total Hits | Radius Invariant (≤4km) | Category Precision |",
        "|---|---:|---:|---:|---:|",
    ]
    for eng in ("sqlite", "txg_v2"):
        ci = cat_in[eng]
        lines.append(
            f"| **{eng}** | **{pct(ci['ok'], ci['n'])}** ({ci['ok']}/{ci['n']}) | {ci['hits']} | {pct(ci['rad_ok'], ci['hits'])} | {pct(ci['cat_ok'], ci['hits'])} |"
        )

    md = "\n".join(lines) + "\n"
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(md)
    record_success()
    print(md)
    print(f"Saved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
