#!/usr/bin/env python3
"""
Planet-scale Global Reverse Geocoding & Autocomplete Benchmark
(`sqlite` vs `txg_v2` vs `google`, `mapbox`, `pelias`, `arcgis`, `photon`).

Evaluates both address and non-address workloads across 5 continents:
  1. Reverse Geocoding: 100 coordinates across all 9 countries of `eval/third_party_global_holdout.json`
     + 20 non-address civic POI coordinates from `eval/third_party_non_address_holdout.json`.
  2. Typeahead / Autocomplete: 27 global street addresses + 30 non-address POIs/airports/neighborhoods
     tested at prefix lengths 4, 6, 8, 12 chars — both focus-biased (~1.5 km jitter) and unfocused.

All external provider responses are cached permanently in SQLite (`eval/cache/competitors_tasks.sqlite`)
so re-runs cost $0 and never re-query cached coordinates/prefixes.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import os
import random
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.error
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


class TaskCache:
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

    def get(self, task: str, provider: str, key: str) -> tuple[list[dict[str, Any]], float] | None:
        with self._lock:
            row = self.conn.execute(
                "SELECT results_json, latency_ms FROM task_responses WHERE task=? AND provider=? AND key=?",
                (task, provider, key),
            ).fetchone()
        if row is None:
            return None
        return json.loads(row[0]), float(row[1])

    def put(self, task: str, provider: str, key: str, results: list[dict[str, Any]], ms: float) -> None:
        now = dt.datetime.now(dt.timezone.utc).isoformat()
        with self._lock:
            self.conn.execute(
                """
                INSERT OR REPLACE INTO task_responses (task, provider, key, fetched_at, latency_ms, results_json)
                VALUES (?, ?, ?, ?, ?, ?)
                """,
                (task, provider, key, now, ms, json.dumps(results, ensure_ascii=False)),
            )
            self.conn.commit()


def http_get_json(url: str, timeout: float = 15.0) -> tuple[dict[str, Any], float]:
    req = urllib.request.Request(url, headers={"User-Agent": "texspace-bench/0.6"})
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8", errors="replace"))
    return data, (time.perf_counter() - t0) * 1000.0


# ---- Local texspace runners ----

def run_reverse_local(bin_path: Path, db_path: Path, is_txg: bool, lat: float, lon: float) -> tuple[list[dict[str, Any]], float]:
    if is_txg:
        cmd = [str(bin_path), "txg", "--txg", str(db_path), "--mode", "reverse", "--lat", str(lat), "--lon", str(lon), "--limit", "5", "--json"]
    else:
        cmd = [str(bin_path), "reverse", "--db", str(db_path), "--lat", str(lat), "--lon", str(lon), "--limit", "5", "--json"]
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0 or not p.stdout.strip():
        return [], ms
    d = json.loads(p.stdout)
    reported_ms = float(d.get("total_ms", ms)) if not is_txg else ms
    return d.get("results") or [], reported_ms


def run_autocomplete_local(
    bin_path: Path,
    db_path: Path,
    is_txg: bool,
    prefix: str,
    focus: tuple[float, float] | None,
) -> tuple[list[dict[str, Any]], float]:
    if is_txg:
        cmd = [str(bin_path), "txg", "--txg", str(db_path), "--mode", "autocomplete", "--limit", "5", "--json"]
    else:
        cmd = [str(bin_path), "autocomplete", "--db", str(db_path), "--limit", "5", "--json"]
    if focus is not None:
        cmd += ["--focus-lat", f"{focus[0]:.5f}", "--focus-lon", f"{focus[1]:.5f}"]
    cmd.append(prefix)
    t0 = time.perf_counter()
    p = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0 or not p.stdout.strip():
        return [], ms
    d = json.loads(p.stdout)
    reported_ms = float((d.get("timings") or {}).get("total_ms", ms)) if not is_txg else ms
    return d.get("results") or [], reported_ms


# ---- External competitor Reverse adapters ----

def ext_reverse(provider: str, lat: float, lon: float) -> tuple[list[dict[str, Any]], float]:
    if provider == "google":
        key = os.environ.get("GOOGLE_MAPS_API_KEY") or os.environ.get("GOOGLE_API_KEY")
        url = "https://maps.googleapis.com/maps/api/geocode/json?" + urllib.parse.urlencode({"latlng": f"{lat:.6f},{lon:.6f}", "key": key})
        d, ms = http_get_json(url)
        out = []
        for item in d.get("results", [])[:5]:
            loc = (item.get("geometry") or {}).get("location") or {}
            if "lat" in loc and "lng" in loc:
                comps = {t: c.get("long_name", "") for c in item.get("address_components", []) for t in c.get("types", [])}
                out.append({"lat": float(loc["lat"]), "lon": float(loc["lng"]), "label": item.get("formatted_address", ""), "components": comps})
        return out, ms
    if provider == "mapbox":
        tok = os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN")
        url = "https://api.mapbox.com/search/geocode/v6/reverse?" + urllib.parse.urlencode({"longitude": f"{lon:.6f}", "latitude": f"{lat:.6f}", "limit": "1", "access_token": tok})
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": props.get("full_address") or props.get("name", ""), "components": props.get("context") or {}})
        return out, ms
    if provider == "pelias":
        key = os.environ.get("GEOCODE_EARTH_API_KEY") or os.environ.get("PELIAS_API_KEY")
        url = "https://api.geocode.earth/v1/reverse?" + urllib.parse.urlencode({"point.lat": f"{lat:.6f}", "point.lon": f"{lon:.6f}", "size": "5", "api_key": key})
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": props.get("label") or props.get("name", ""), "components": {k: props.get(k) for k in ("locality", "region", "country", "postalcode") if props.get(k)}})
        return out, ms
    if provider == "arcgis":
        url = "https://geocode.arcgis.com/arcgis/rest/services/World/GeocodeServer/reverseGeocode?" + urllib.parse.urlencode({"location": f"{lon:.6f},{lat:.6f}", "f": "json"})
        d, ms = http_get_json(url)
        loc = d.get("location") or {}
        addr = d.get("address") or {}
        if "y" in loc and "x" in loc:
            return [{"lat": float(loc["y"]), "lon": float(loc["x"]), "label": addr.get("LongLabel") or addr.get("Match_addr", ""), "components": addr}], ms
        return [], ms
    if provider == "photon":
        url = "https://photon.komoot.io/reverse?" + urllib.parse.urlencode({"lat": f"{lat:.6f}", "lon": f"{lon:.6f}", "limit": "5"})
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                parts = [props.get(k) for k in ("name", "housenumber", "street", "city", "state", "postcode", "country") if props.get(k)]
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": ", ".join(str(x) for x in parts), "components": props})
        return out, ms
    if provider == "here":
        key = os.environ.get("HERE_API_KEY") or ""
        url = "https://revgeocode.search.hereapi.com/v1/revgeocode?" + urllib.parse.urlencode({"at": f"{lat:.6f},{lon:.6f}", "limit": "5", "apiKey": key})
        d, ms = http_get_json(url)
        out = []
        for item in d.get("items", [])[:5]:
            pos = item.get("position") or {}
            addr = item.get("address") or {}
            if "lat" in pos and "lng" in pos:
                out.append({
                    "lat": float(pos["lat"]),
                    "lon": float(pos["lng"]),
                    "label": addr.get("label") or item.get("title", ""),
                    "components": {k: addr.get(k) for k in ("city", "district", "county", "state", "countryName", "postalCode") if addr.get(k)},
                })
        return out, ms
    return [], 0.0


# ---- External competitor Autocomplete adapters ----

def ext_autocomplete(provider: str, prefix: str, focus: tuple[float, float] | None) -> tuple[list[dict[str, Any]], float]:
    if provider == "mapbox":
        tok = os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN")
        params: dict[str, str] = {"q": prefix, "autocomplete": "true", "limit": "5", "access_token": tok or ""}
        if focus is not None:
            params["proximity"] = f"{focus[1]:.5f},{focus[0]:.5f}"
        url = "https://api.mapbox.com/search/geocode/v6/forward?" + urllib.parse.urlencode(params)
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": props.get("full_address") or props.get("name", "")})
        return out, ms
    if provider == "pelias":
        key = os.environ.get("GEOCODE_EARTH_API_KEY") or os.environ.get("PELIAS_API_KEY")
        params = {"text": prefix, "size": "5", "api_key": key or ""}
        if focus is not None:
            params["focus.point.lat"] = f"{focus[0]:.5f}"
            params["focus.point.lon"] = f"{focus[1]:.5f}"
        url = "https://api.geocode.earth/v1/autocomplete?" + urllib.parse.urlencode(params)
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": props.get("label") or props.get("name", "")})
        return out, ms
    if provider == "arcgis":
        # ArcGIS suggest -> magicKey is 2-step, whereas findAddressCandidates with SingleLine+location
        # gives direct coordinates in 1 RTT; for short prefixes also try suggest+resolve top-3 if needed.
        params = {"SingleLine": prefix, "f": "json", "maxLocations": "5", "outFields": "Match_addr"}
        if focus is not None:
            params["location"] = f"{focus[1]:.5f},{focus[0]:.5f}"
        url = "https://geocode.arcgis.com/arcgis/rest/services/World/GeocodeServer/findAddressCandidates?" + urllib.parse.urlencode(params)
        d, ms = http_get_json(url)
        out = []
        for cand in d.get("candidates", [])[:5]:
            loc = cand.get("location") or {}
            if "y" in loc and "x" in loc:
                out.append({"lat": float(loc["y"]), "lon": float(loc["x"]), "label": cand.get("address", "")})
        return out, ms
    if provider == "photon":
        params = {"q": prefix, "limit": "5"}
        if focus is not None:
            params["lat"] = f"{focus[0]:.5f}"
            params["lon"] = f"{focus[1]:.5f}"
        url = "https://photon.komoot.io/api?" + urllib.parse.urlencode(params)
        d, ms = http_get_json(url)
        out = []
        for feat in d.get("features", [])[:5]:
            c = (feat.get("geometry") or {}).get("coordinates") or []
            props = feat.get("properties") or {}
            if len(c) >= 2:
                out.append({"lat": float(c[1]), "lon": float(c[0]), "label": props.get("name") or props.get("street", "")})
        return out, ms
    if provider == "here":
        key = os.environ.get("HERE_API_KEY") or ""
        # HERE Autosuggest requires `at`; use (0,0) for unfocused global typeahead.
        at_str = f"{focus[0]:.5f},{focus[1]:.5f}" if focus is not None else "0,0"
        params = {"q": prefix, "at": at_str, "limit": "5", "apiKey": key}
        url = "https://autosuggest.search.hereapi.com/v1/autosuggest?" + urllib.parse.urlencode(params)
        d, ms = http_get_json(url)
        out = []
        for item in d.get("items", [])[:5]:
            pos = item.get("position") or {}
            addr = item.get("address") or {}
            if "lat" in pos and "lng" in pos:
                out.append({"lat": float(pos["lat"]), "lon": float(pos["lng"]), "label": addr.get("label") or item.get("title", "")})
        return out, ms
    return [], 0.0


MIN_DELAYS = {
    "google": 0.04,
    "mapbox": 0.04,
    "here": 0.22,
    "pelias": 0.18,
    "arcgis": 0.15,
    "photon": 1.05,
}


def fetch_cached(
    cache: TaskCache,
    task: str,
    provider: str,
    key: str,
    fn,
    delay_s: float,
    last_call: list[float],
) -> tuple[list[dict[str, Any]], float, bool]:
    hit = cache.get(task, provider, key)
    if hit is not None:
        return hit[0], hit[1], True
    wait = delay_s - (time.perf_counter() - last_call[0])
    if wait > 0:
        time.sleep(wait)
    for attempt in range(3):
        try:
            last_call[0] = time.perf_counter()
            res, ms = fn()
            cache.put(task, provider, key, res, ms)
            return res, ms, False
        except Exception as e:
            if attempt == 2:
                print(f"  [{task}:{provider}] error on {key!r}: {e}", file=sys.stderr, flush=True)
                return [], 0.0, False
            time.sleep(1.0 * (attempt + 1))
    return [], 0.0, False


def main() -> None:
    load_dotenv()
    ap = argparse.ArgumentParser(description="Global reverse geocoding & autocomplete benchmark (SQLite vs TXG v2 vs competitors)")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--sqlite-db", type=Path, default=Path("data/global"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--addr-holdout", type=Path, default=Path("eval/third_party_global_holdout.json"))
    ap.add_argument("--na-holdout", type=Path, default=Path("eval/third_party_non_address_holdout.json"))
    ap.add_argument("--competitors", type=str, default="", help="Comma-separated external engines: google,mapbox,pelias,arcgis,photon")
    ap.add_argument("--ac-competitors", type=str, default="", help="Override external engines for autocomplete (default: same minus google)")
    ap.add_argument("--cache", type=Path, default=Path("eval/cache/competitors_tasks.sqlite"))
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--report", type=Path, default=Path("eval/global_reverse_autocomplete_report.md"))
    args = ap.parse_args()
    record_success = start_run(args.report, args.txg_db, args.bin)

    rev_comps = [p.strip().lower() for p in args.competitors.split(",") if p.strip()]
    ac_comps = (
        [p.strip().lower() for p in args.ac_competitors.split(",") if p.strip()]
        if args.ac_competitors.strip()
        else [p for p in rev_comps if p != "google"]
    )
    cache = TaskCache(args.cache)

    addr_doc = json.loads(args.addr_holdout.read_text())
    na_doc = json.loads(args.na_holdout.read_text())

    # 1. Sample 100 address holdout coordinates (10 per slice) + 20 non-address civic POI coordinates
    by_cat: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for q in addr_doc["queries"]:
        by_cat[q["category"]].append(q)
    rev_cases: list[dict[str, Any]] = []
    for cat in sorted(by_cat.keys()):
        for q in by_cat[cat][:10]:
            rev_cases.append({"kind": "address_holdout", **q})
    civic_na = [q for q in na_doc["queries"] if q["category"] == "na_civic_pois"]
    for q in civic_na[:20]:
        rev_cases.append({"kind": "non_address_poi", **q})

    # 2. Sample 27 addresses + 30 non-address queries (civic POIs, airports, neighborhoods) for autocomplete
    ac_cases: list[dict[str, Any]] = []
    for cat in sorted(by_cat.keys()):
        if cat == "tp_tw_taipei_cjk":
            continue
        for q in by_cat[cat][:3]:
            if len(q["query"].strip()) >= 12:
                ac_cases.append({"kind": "address", "tol_m": 400.0, **q})
    ac_cases = ac_cases[:30]

    na_by_cat: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for q in na_doc["queries"]:
        if q["category"] in ("na_civic_pois", "na_airport_name", "na_neighborhood_admin") and len(q["query"].strip()) >= 12:
            na_by_cat[q["category"]].append(q)
    for cat, cap in [("na_civic_pois", 12), ("na_airport_name", 10), ("na_neighborhood_admin", 8)]:
        for q in na_by_cat[cat][:cap]:
            ac_cases.append({"kind": "non_address", "tol_m": max(float(q["max_error_m"]), 1500.0), **q})

    def score_reverse_rows(rows: list[tuple[dict[str, Any], list[dict[str, Any]], float]]) -> dict[str, Any]:
        errs = []
        lt50 = lt150 = lt500 = loc_ok = loc_tot = hit_any = 0
        latencies = []
        by_kind = defaultdict(lambda: {"n": 0, "lt150": 0, "lt500": 0, "errs": []})
        for c, res, ms in rows:
            latencies.append(ms)
            bk = by_kind[c["kind"]]
            bk["n"] += 1
            if not res:
                continue
            hit_any += 1
            top = res[0]
            d_m = haversine_m(c["expected_lat"], c["expected_lon"], float(top["lat"]), float(top["lon"]))
            errs.append(d_m)
            bk["errs"].append(d_m)
            if d_m <= 50.0:
                lt50 += 1
            if d_m <= 150.0:
                lt150 += 1
                bk["lt150"] += 1
            if d_m <= 500.0:
                lt500 += 1
                bk["lt500"] += 1
            exp_loc = ((c.get("expected_components") or {}).get("locality") or "").strip().lower()
            if exp_loc:
                loc_tot += 1
                blob = (
                    (top.get("label") or "")
                    + " "
                    + json.dumps(top.get("hierarchy") or top.get("components") or {}, ensure_ascii=False)
                ).lower()
                if exp_loc in blob:
                    loc_ok += 1
        return {
            "n": len(rev_cases),
            "hit_any": hit_any,
            "lt50": lt50,
            "lt150": lt150,
            "lt500": lt500,
            "loc_ok": loc_ok,
            "loc_tot": loc_tot,
            "med_m": percentile(errs, 50),
            "p90_m": percentile(errs, 90),
            "p50_ms": percentile(latencies, 50),
            "p95_ms": percentile(latencies, 95),
            "by_kind": dict(by_kind),
        }

    # Run Reverse Geocoding (local + parallel external competitors)
    rev_engines = ["sqlite", "txg_v2"] + rev_comps
    rev_stats: dict[str, dict[str, Any]] = {}
    for eng, db_path, is_txg in [("sqlite", args.sqlite_db, False), ("txg_v2", args.txg_db, True)]:
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
            rows = list(
                pool.map(
                    lambda c: (c, *run_reverse_local(args.bin, db_path, is_txg, c["expected_lat"], c["expected_lon"])),
                    rev_cases,
                )
            )
        rev_stats[eng] = score_reverse_rows(rows)

    def _run_ext_rev(prov: str) -> tuple[str, dict[str, Any]]:
        print(f"[reverse:{prov}] evaluating {len(rev_cases)} coords...", file=sys.stderr, flush=True)
        last = [0.0]
        cached = fetched = 0
        rows = []
        for c in rev_cases:
            k = f"{c['expected_lat']:.6f},{c['expected_lon']:.6f}"
            res, ms, was_c = fetch_cached(
                cache, "reverse", prov, k, lambda c=c: ext_reverse(prov, c["expected_lat"], c["expected_lon"]), MIN_DELAYS.get(prov, 0.2), last
            )
            cached += int(was_c)
            fetched += int(not was_c)
            rows.append((c, res, ms))
        print(f"[reverse:{prov}] done (cached={cached}, fetched={fetched})", file=sys.stderr, flush=True)
        return prov, score_reverse_rows(rows)

    if rev_comps:
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(rev_comps)) as pool:
            for prov, st in pool.map(_run_ext_rev, rev_comps):
                rev_stats[prov] = st

    # Run Autocomplete (prefix lengths 4, 6, 8, 12; focused and unfocused)
    rng = random.Random(20261203)
    ac_focus_map = {
        c["id"]: (c["expected_lat"] + rng.uniform(-0.012, 0.012), c["expected_lon"] + rng.uniform(-0.012, 0.012))
        for c in ac_cases
    }
    prefixes = [4, 6, 8, 12]
    ac_engines = ["sqlite", "txg_v2"] + ac_comps
    ac_stats: dict[str, Any] = {}

    def score_ac_rows(rows: list[tuple[dict[str, Any], int, list[dict[str, Any]], float]]) -> dict[int, dict[str, Any]]:
        by_plen = {p: {"n": 0, "hit": 0, "addr_n": 0, "addr_hit": 0, "na_n": 0, "na_hit": 0, "ms": []} for p in prefixes}
        for c, plen, res, ms in rows:
            b = by_plen[plen]
            b["n"] += 1
            b["ms"].append(ms)
            hit = any(
                haversine_m(c["expected_lat"], c["expected_lon"], float(r["lat"]), float(r["lon"])) <= c["tol_m"]
                for r in res[:5]
            )
            if hit:
                b["hit"] += 1
            if c["kind"] == "address":
                b["addr_n"] += 1
                if hit:
                    b["addr_hit"] += 1
            else:
                b["na_n"] += 1
                if hit:
                    b["na_hit"] += 1
        return by_plen

    for eng, db_path, is_txg in [("sqlite", args.sqlite_db, False), ("txg_v2", args.txg_db, True)]:
        mode_stats: dict[str, Any] = {}
        for mode_name, use_focus in [("focused", True), ("unfocused", False)]:
            tasks = [
                (c, plen, c["query"][:plen].strip(), ac_focus_map[c["id"]] if use_focus else None)
                for c in ac_cases
                for plen in prefixes
            ]
            with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
                rows = list(
                    pool.map(
                        lambda t: (t[0], t[1], *run_autocomplete_local(args.bin, db_path, is_txg, t[2], t[3])),
                        tasks,
                    )
                )
            mode_stats[mode_name] = score_ac_rows(rows)
        ac_stats[eng] = mode_stats

    def _run_ext_ac(prov: str) -> tuple[str, dict[str, Any]]:
        print(f"[autocomplete:{prov}] evaluating {len(ac_cases) * len(prefixes) * 2} prefixes...", file=sys.stderr, flush=True)
        last = [0.0]
        cached = fetched = 0
        mode_stats: dict[str, Any] = {}
        for mode_name, use_focus in [("focused", True), ("unfocused", False)]:
            rows = []
            for c in ac_cases:
                foc = ac_focus_map[c["id"]] if use_focus else None
                for plen in prefixes:
                    pref = c["query"][:plen].strip()
                    k = f"{mode_name}|{pref}|{f'{foc[0]:.4f},{foc[1]:.4f}' if foc else 'none'}"
                    res, ms, was_c = fetch_cached(
                        cache, "autocomplete", prov, k, lambda pref=pref, foc=foc: ext_autocomplete(prov, pref, foc), MIN_DELAYS.get(prov, 0.2), last
                    )
                    cached += int(was_c)
                    fetched += int(not was_c)
                    rows.append((c, plen, res, ms))
            mode_stats[mode_name] = score_ac_rows(rows)
        print(f"[autocomplete:{prov}] done (cached={cached}, fetched={fetched})", file=sys.stderr, flush=True)
        return prov, mode_stats

    if ac_comps:
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(ac_comps)) as pool:
            for prov, ms_dict in pool.map(_run_ext_ac, ac_comps):
                ac_stats[prov] = ms_dict

    eng_title = ", ".join(rev_engines)
    lines = [
        f"# Global Planet Reverse Geocoding & Autocomplete Benchmark ({eng_title})",
        "",
        f"- **Reverse set:** {len(rev_cases)} coordinates (100 across 9 countries from `eval/third_party_global_holdout.json` + 20 non-address civic POIs)",
        f"- **Autocomplete set:** {len(ac_cases)} queries (27 global addresses + 30 non-address POIs/airports/neighborhoods) × 4 prefix lengths (`4, 6, 8, 12`) × 2 modes (`focused`, `unfocused`)",
        f"- **Note:** Google Places Autocomplete API is not enabled on the Geocoding key (`REQUEST_DENIED`), so Google is evaluated on Reverse Geocoding and Forward Geocoding.",
        "",
        "## 1. Global Reverse Geocoding",
        "",
        "| Engine | Coords | Top-1 ≤50m | Top-1 ≤150m | Top-1 ≤500m | Locality Match | Median Err | P90 Err | p50 / p95 ms |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for eng in rev_engines:
        s = rev_stats[eng]
        lines.append(
            f"| **{eng}** | {s['n']} | {pct(s['lt50'], s['n'])} | {pct(s['lt150'], s['n'])} | {pct(s['lt500'], s['n'])} "
            f"| {pct(s['loc_ok'], s['loc_tot'])} | {s['med_m']:.1f}m | {s['p90_m']:.1f}m | {s['p50_ms']:.1f} / {s['p95_ms']:.1f} |"
        )
    lines += ["", "Reverse breakdown by point type (Top-1 ≤150m / Median Error):"]
    for kind in ("address_holdout", "non_address_poi"):
        parts = []
        n_k = rev_stats["sqlite"]["by_kind"][kind]["n"]
        for eng in rev_engines:
            ek = rev_stats[eng]["by_kind"][kind]
            parts.append(f"{eng} **{pct(ek['lt150'], ek['n'])}** (med {percentile(ek['errs'], 50):.1f}m)")
        lines.append(f"- `{kind}` (n={n_k}): " + " · ".join(parts))

    lines += ["", "## 2. Global Autocomplete / Typeahead (Top-5 Recall)", ""]
    for mode_title, mode_key in [
        ("### Focus-Biased (~1.5 km viewport focus)", "focused"),
        ("### Unfocused (Global Cold Typeahead, No Focus Point)", "unfocused"),
    ]:
        lines.append(mode_title)
        lines.append("")
        hdr = "| Engine | 4 chars (Addr/NA) | 6 chars (Addr/NA) | 8 chars (Addr/NA) | 12 chars (Addr/NA) | p50 ms |"
        sep = "|---|---:|---:|---:|---:|---:|"
        lines.extend([hdr, sep])
        for eng in ac_engines:
            cols = []
            all_ms = []
            for plen in prefixes:
                b = ac_stats[eng][mode_key][plen]
                all_ms.extend(b["ms"])
                cols.append(f"**{pct(b['hit'], b['n'])}** ({pct(b['addr_hit'], b['addr_n'])}/{pct(b['na_hit'], b['na_n'])})")
            lines.append(f"| **{eng}** | " + " | ".join(cols) + f" | {percentile(all_ms, 50):.1f} |")
        lines.append("")

    md = "\n".join(lines) + "\n"
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(md)
    record_success()
    print(md)
    print(f"Saved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
