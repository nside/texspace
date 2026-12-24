#!/usr/bin/env python3
"""
Head-to-head geocoder evaluation harness comparing `texspace` against competing geocoders:
  - texspace   (local `texspace batch` stdin/stdout)
  - nominatim  (https://nominatim.openstreetmap.org/search — free OSM geocoder, 1.15s rate limit)
  - arcgis     (Esri World Geocoding Service `findAddressCandidates` — free commercial baseline)
  - census     (US Census Bureau TIGER/Line onelineaddress geocoder — free US baseline)
  - photon     (https://photon.komoot.io/api/ — free OSM/OpenSearch geocoder)
  - pelias     ($PELIAS_URL or https://api.geocode.earth/v1/search with $GEOCODE_EARTH_API_KEY)
  - google     (Google Maps Geocoding API with $GOOGLE_MAPS_API_KEY)
  - mapbox     (Mapbox Geocoding v6 with $MAPBOX_ACCESS_TOKEN)
  - here       (HERE Geocode v1 with $HERE_API_KEY)

Every external API response is persisted in a local SQLite cache (`eval/cache/competitors.sqlite`)
so repeated analysis runs make zero network calls and cost $0.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import math
import os
import re
import sqlite3
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run


USER_AGENT = "texspace-benchmark/0.1 (+https://github.com/local/texspace)"

PROVIDER_ALIASES = {
    "google_maps": "google",
    "googlemaps": "google",
    "here_maps": "here",
    "heremaps": "here",
    "geocode_earth": "pelias",
    "geocodeearth": "pelias",
}


class FatalProviderError(RuntimeError):
    """Auth/config error (e.g. HTTP 401/403 or Google REQUEST_DENIED) that should not be retried."""


class RetryableApiError(RuntimeError):
    """Transient API rate-limit/server error that should trigger backoff retry."""


def load_dotenv(path: Path = Path(".env")) -> None:
    """Minimal stdlib `.env` loader (does not overwrite existing environment variables)."""
    if not path.is_file():
        return
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip().strip('"').strip("'")
        if k and v and k not in os.environ:
            os.environ[k] = v


def check_provider_credentials(provider: str) -> str | None:
    """Return missing credential explanation string if provider is unconfigured, else None."""
    if provider == "google":
        if not (os.environ.get("GOOGLE_MAPS_API_KEY") or os.environ.get("GOOGLE_API_KEY")):
            return "GOOGLE_MAPS_API_KEY (or GOOGLE_API_KEY)"
    elif provider == "mapbox":
        if not (os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN")):
            return "MAPBOX_ACCESS_TOKEN (or MAPBOX_TOKEN)"
    elif provider == "here":
        if not os.environ.get("HERE_API_KEY"):
            return "HERE_API_KEY"
    elif provider == "pelias":
        if not (
            os.environ.get("PELIAS_URL")
            or os.environ.get("GEOCODE_EARTH_API_KEY")
            or os.environ.get("PELIAS_API_KEY")
        ):
            return "GEOCODE_EARTH_API_KEY (or self-hosted PELIAS_URL)"
    return None


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(round((pct / 100.0) * (len(s) - 1)))))
    return s[idx]


class ResponseCache:
    def __init__(self, db_path: Path) -> None:
        db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self.conn = sqlite3.connect(str(db_path), check_same_thread=False)
        self.conn.execute("PRAGMA journal_mode=WAL")
        self.conn.execute(
            """
            CREATE TABLE IF NOT EXISTS responses (
                provider     TEXT NOT NULL,
                query        TEXT NOT NULL,
                fetched_at   TEXT NOT NULL,
                latency_ms   REAL NOT NULL,
                results_json TEXT NOT NULL,
                PRIMARY KEY (provider, query)
            )
            """
        )
        self.conn.commit()

    def get(self, provider: str, query: str) -> tuple[list[dict[str, Any]], float] | None:
        with self._lock:
            row = self.conn.execute(
                "SELECT results_json, latency_ms FROM responses WHERE provider = ? AND query = ?",
                (provider, query),
            ).fetchone()
        if not row:
            return None
        return json.loads(row[0]), float(row[1])

    def put(self, provider: str, query: str, results: list[dict[str, Any]], latency_ms: float) -> None:
        with self._lock:
            self.conn.execute(
                """
                INSERT OR REPLACE INTO responses (provider, query, fetched_at, latency_ms, results_json)
                VALUES (?, ?, ?, ?, ?)
                """,
                (
                    provider,
                    query,
                    datetime.now(timezone.utc).isoformat(),
                    latency_ms,
                    json.dumps(results, ensure_ascii=False),
                ),
            )
            self.conn.commit()


def http_get_json(url: str, timeout: float = 15.0) -> tuple[Any, float]:
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"})
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return data, elapsed_ms


def run_texspace_batch(
    bin_path: Path,
    db_path: Path,
    queries: list[dict[str, Any]],
    top_k: int,
    threads: int = 1,
) -> dict[str, tuple[list[dict[str, Any]], float]]:
    """Run all queries through a single warm `texspace batch` process (zero startup overhead)."""
    cmd = [
        str(bin_path),
        "batch",
        "--db",
        str(db_path),
        "--limit",
        str(max(top_k, 5)),
        "--threads",
        str(threads),
    ]
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    payload = "\n".join(json.dumps({"id": q["id"], "query": q["query"]}) for q in queries) + "\n"
    stdout, stderr = proc.communicate(payload, timeout=300)
    if proc.returncode != 0:
        raise RuntimeError(f"texspace batch failed ({proc.returncode}): {stderr}")

    out: dict[str, tuple[list[dict[str, Any]], float]] = {}
    for line in stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        rec = json.loads(line)
        results = []
        for r in rec.get("results", []):
            ml = (r.get("match_level") or r.get("match_type") or "").lower()
            lyr = (r.get("layer") or "").lower()
            prec = (
                "address"
                if ml in ("parcel", "parcel_apn", "address", "rooftop", "interpolated", "interpolated_building", "plus_code", "coordinate")
                else "street"
                if ml == "intersection" or lyr == "street"
                else "poi"
                if lyr in ("venue", "landmark", "campus", "poi") or ml in ("poi", "landmark", "venue", "campus")
                else "coarse"
            )
            results.append(
                {
                    "lat": r["lat"],
                    "lon": r["lon"],
                    "label": r.get("label", r.get("name", "")),
                    "match_type": ml,
                    "layer": lyr,
                    "housenumber": r.get("housenumber") or (r.get("components") or {}).get("housenumber"),
                    "confidence": float(r.get("confidence", 0.5)),
                    "precision": prec,
                }
            )
        elapsed_ms = float(rec.get("total_ms", rec.get("ms", 0.0)))
        out[rec["id"]] = (results, elapsed_ms)
    return out


def query_photon(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    # Bias loosely to US West/Pacific without restricting results
    url = f"https://photon.komoot.io/api/?q={urllib.parse.quote(q)}&limit={limit}"
    data, ms = http_get_json(url)
    results = []
    for feat in data.get("features", []):
        coords = feat.get("geometry", {}).get("coordinates", [])
        if len(coords) < 2:
            continue
        props = feat.get("properties", {})
        parts = [
            " ".join(x for x in [props.get("housenumber"), props.get("street")] if x),
            props.get("name"),
            props.get("city"),
            props.get("state"),
            props.get("postcode"),
        ]
        label = ", ".join(p for p in parts if p)
        results.append({"lat": float(coords[1]), "lon": float(coords[0]), "label": label})
    return results, ms


# When True (auto-enabled on global benchmarks or via `--global-mode`), all external providers
# run strictly worldwide with ZERO `country=us` / `region=us` / `sourceCountry=USA` bias!
GLOBAL_MODE = False


def query_nominatim(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    url = (
        f"https://nominatim.openstreetmap.org/search?q={urllib.parse.quote(q)}"
        f"&format=jsonv2&limit={limit}" + ("" if GLOBAL_MODE else "&countrycodes=us")
    )
    data, ms = http_get_json(url)
    results = []
    for item in data:
        results.append(
            {
                "lat": float(item["lat"]),
                "lon": float(item["lon"]),
                "label": item.get("display_name", ""),
            }
        )
    return results, ms


def parse_pelias_response(data: dict[str, Any], limit: int) -> list[dict[str, Any]]:
    results = []
    for feat in data.get("features", [])[:limit]:
        coords = feat.get("geometry", {}).get("coordinates", [])
        if len(coords) < 2:
            continue
        props = feat.get("properties", {})
        layer = (props.get("layer") or "").lower()
        prec = (
            "address"
            if layer == "address"
            else "street"
            if layer in ("street", "intersection")
            else "poi"
            if layer == "venue"
            else "coarse"
        )
        results.append(
            {
                "lat": float(coords[1]),
                "lon": float(coords[0]),
                "label": props.get("label", props.get("name", "")),
                "housenumber": props.get("housenumber"),
                "confidence": float(props.get("confidence", 0.5)),
                "precision": prec,
            }
        )
    return results


def query_pelias(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    base = os.environ.get("PELIAS_URL", "https://api.geocode.earth/v1/search").rstrip("/")
    api_key = os.environ.get("GEOCODE_EARTH_API_KEY") or os.environ.get("PELIAS_API_KEY")
    if "api.geocode.earth" in base and not api_key:
        raise FatalProviderError(
            "GEOCODE_EARTH_API_KEY or self-hosted PELIAS_URL required for pelias provider"
        )
    if not base.endswith("/v1/search"):
        base += "/v1/search"
    params = {"text": q, "size": str(limit)}
    if not GLOBAL_MODE:
        params["boundary.country"] = "US"
    if api_key:
        params["api_key"] = api_key
    url = f"{base}?{urllib.parse.urlencode(params)}"
    data, ms = http_get_json(url)
    return parse_pelias_response(data, limit), ms


def parse_google_response(data: dict[str, Any], limit: int) -> list[dict[str, Any]]:
    status = data.get("status", "")
    if status == "ZERO_RESULTS" or (status == "INVALID_REQUEST" and not data.get("error_message")):
        return []
    if status in ("OVER_QUERY_LIMIT", "OVER_DAILY_LIMIT", "UNKNOWN_ERROR"):
        raise RetryableApiError(f"Google Maps API {status}: {data.get('error_message', '')}")
    if status != "OK":
        raise FatalProviderError(f"Google Maps API {status}: {data.get('error_message', '')}")
    results = []
    for item in data.get("results", [])[:limit]:
        geom = item.get("geometry", {})
        loc = geom.get("location", {})
        if "lat" in loc and "lng" in loc:
            loc_type = geom.get("location_type", "")
            types = set(item.get("types", []))
            partial = bool(item.get("partial_match", False))
            if types & {"street_address", "premise", "subpremise"} or loc_type in ("ROOFTOP", "RANGE_INTERPOLATED"):
                prec = "address" if not (types & {"point_of_interest", "establishment", "school", "hospital"}) else "poi"
            elif types & {"intersection", "route"}:
                prec = "street"
            elif types & {"point_of_interest", "establishment", "park", "university", "airport"}:
                prec = "poi"
            else:
                prec = "coarse"
            base_conf = {"ROOFTOP": 0.95, "RANGE_INTERPOLATED": 0.82, "GEOMETRIC_CENTER": 0.65, "APPROXIMATE": 0.35}.get(loc_type, 0.5)
            if partial:
                base_conf *= 0.75
            hnum = None
            for comp in item.get("address_components", []):
                if "street_number" in comp.get("types", []):
                    hnum = comp.get("short_name")
                    break
            results.append(
                {
                    "lat": float(loc["lat"]),
                    "lon": float(loc["lng"]),
                    "label": item.get("formatted_address", ""),
                    "housenumber": hnum,
                    "confidence": round(base_conf, 3),
                    "precision": prec,
                }
            )
    return results


def query_google(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    api_key = os.environ.get("GOOGLE_MAPS_API_KEY") or os.environ.get("GOOGLE_API_KEY")
    if not api_key:
        raise FatalProviderError("GOOGLE_MAPS_API_KEY env var required for google provider")
    params = {"address": q, "key": api_key}
    if not GLOBAL_MODE:
        params["region"] = "us"
    url = "https://maps.googleapis.com/maps/api/geocode/json?" + urllib.parse.urlencode(params)
    data, ms = http_get_json(url)
    return parse_google_response(data, limit), ms


def parse_mapbox_response(data: dict[str, Any], limit: int) -> list[dict[str, Any]]:
    results = []
    for feat in data.get("features", [])[:limit]:
        coords = feat.get("geometry", {}).get("coordinates", [])
        if len(coords) < 2:
            continue
        props = feat.get("properties", {})
        label = props.get("full_address") or props.get("name_preferred") or props.get("name", "")
        ftype = (props.get("feature_type") or "").lower()
        prec = (
            "address"
            if ftype in ("address", "secondary_address")
            else "street"
            if ftype == "street"
            else "poi"
            if ftype == "poi"
            else "coarse"
        )
        mc = (props.get("match_code") or {}).get("confidence", "")
        conf = {"exact": 0.96, "high": 0.85, "medium": 0.60, "low": 0.30}.get(mc, 0.55)
        hnum = ((props.get("context") or {}).get("address") or {}).get("address_number")
        results.append(
            {
                "lat": float(coords[1]),
                "lon": float(coords[0]),
                "label": label,
                "housenumber": hnum,
                "confidence": conf,
                "precision": prec,
            }
        )
    return results


def query_mapbox(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    token = os.environ.get("MAPBOX_ACCESS_TOKEN") or os.environ.get("MAPBOX_TOKEN")
    if not token:
        raise FatalProviderError("MAPBOX_ACCESS_TOKEN env var required for mapbox provider")
    params = {"q": q, "limit": str(limit), "access_token": token}
    if not GLOBAL_MODE:
        params["country"] = "us"
    url = "https://api.mapbox.com/search/geocode/v6/forward?" + urllib.parse.urlencode(params)
    data, ms = http_get_json(url)
    return parse_mapbox_response(data, limit), ms


def parse_here_response(data: dict[str, Any], limit: int) -> list[dict[str, Any]]:
    results = []
    for item in data.get("items", [])[:limit]:
        pos = item.get("position", {})
        if "lat" in pos and "lng" in pos:
            rtype = (item.get("resultType") or "").lower()
            prec = (
                "address"
                if rtype in ("housenumber", "addressblock")
                else "street"
                if rtype in ("street", "intersection")
                else "poi"
                if rtype == "place"
                else "coarse"
            )
            conf = float((item.get("scoring") or {}).get("queryScore", 0.5))
            addr = item.get("address") or {}
            hnum = addr.get("houseNumber")
            title = item.get("title", "")
            addr_lbl = addr.get("label", "")
            label = addr_lbl if (addr_lbl and title.lower() in addr_lbl.lower()) else (f"{title}, {addr_lbl}" if (title and addr_lbl and rtype == "place") else (title or addr_lbl))
            results.append(
                {
                    "lat": float(pos["lat"]),
                    "lon": float(pos["lng"]),
                    "label": label,
                    "housenumber": hnum,
                    "confidence": conf,
                    "precision": prec,
                }
            )
    return results


def query_here(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    api_key = os.environ.get("HERE_API_KEY")
    if not api_key:
        raise FatalProviderError("HERE_API_KEY env var required for here provider")
    params = {"q": q, "limit": str(limit), "apiKey": api_key}
    if not GLOBAL_MODE:
        params["in"] = "countryCode:USA"
    url = "https://geocode.search.hereapi.com/v1/geocode?" + urllib.parse.urlencode(params)
    data, ms = http_get_json(url)
    return parse_here_response(data, limit), ms


def query_arcgis(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    url = (
        "https://geocode.arcgis.com/arcgis/rest/services/World/GeocodeServer/findAddressCandidates?"
        + urllib.parse.urlencode(
            {
                "SingleLine": q,
                "f": "json",
                "maxLocations": str(limit),
                **({} if GLOBAL_MODE else {"sourceCountry": "USA"}),
                "outFields": "Match_addr,Addr_type,AddNum",
            }
        )
    )
    data, ms = http_get_json(url)
    results = []
    for cand in data.get("candidates", [])[:limit]:
        loc = cand.get("location", {})
        if "y" in loc and "x" in loc:
            attrs = cand.get("attributes") or {}
            atype = attrs.get("Addr_type", "")
            prec = (
                "address"
                if atype in ("PointAddress", "Subaddress", "StreetAddress", "StreetAddressExt")
                else "street"
                if atype in ("StreetName", "StreetInt")
                else "poi"
                if atype == "POI"
                else "coarse"
            )
            score = float(cand.get("score", 50.0)) / 100.0
            results.append(
                {
                    "lat": float(loc["y"]),
                    "lon": float(loc["x"]),
                    "label": cand.get("address", ""),
                    "housenumber": attrs.get("AddNum") or None,
                    "confidence": round(min(1.0, max(0.0, score)), 3),
                    "precision": prec,
                }
            )
    return results, ms


def query_census(q: str, limit: int = 5) -> tuple[list[dict[str, Any]], float]:
    url = (
        "https://geocoding.geo.census.gov/geocoder/locations/onelineaddress?"
        + urllib.parse.urlencode(
            {
                "address": q,
                "benchmark": "Public_AR_Current",
                "format": "json",
            }
        )
    )
    data, ms = http_get_json(url, timeout=20.0)
    results = []
    for m in data.get("result", {}).get("addressMatches", [])[:limit]:
        coords = m.get("coordinates", {})
        if "y" in coords and "x" in coords:
            results.append(
                {
                    "lat": float(coords["y"]),
                    "lon": float(coords["x"]),
                    "label": m.get("matchedAddress", ""),
                }
            )
    return results, ms


EXTERNAL_PROVIDERS = {
    "photon": (query_photon, 1.15),       # polite 1 req/s for public Komoot demo
    "nominatim": (query_nominatim, 1.15), # strict Nominatim 1 req/s policy
    "arcgis": (query_arcgis, 0.25),       # polite 4 req/s Esri World Geocoder
    "census": (query_census, 0.35),       # polite US Census Bureau TIGER geocoder
    "pelias": (query_pelias, 0.25),
    "google": (query_google, 0.05),
    "mapbox": (query_mapbox, 0.05),
    "here": (query_here, 0.22),
}


def select_stratified(
    queries: list[dict[str, Any]],
    per_category: int | None,
    exclude_categories: set[str],
) -> list[dict[str, Any]]:
    by_cat: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for q in queries:
        if q["category"] in exclude_categories:
            continue
        by_cat[q["category"]].append(q)

    selected = []
    for cat in sorted(by_cat.keys()):
        items = by_cat[cat]
        if per_category is not None:
            items = items[:per_category]
        selected.extend(items)
    return selected


PROVIDER_COST_PER_1M_USD = {
    "texspace": "$0 (self-hosted)",
    "texspace_txg": "$0 (static CDN)",
    "google": "$5,000",
    "mapbox": "$750–$5,000",
    "here": "$830",
    "pelias": "$500–$1,000",
    "arcgis": "$40–$500",
    "nominatim": "rate-limited (1/s)",
    "photon": "free / self-hosted",
    "census": "$0 (US-only)",
}


def wilson_ci_95(k: int, n: int) -> tuple[float, float]:
    """95% Wilson score confidence interval (percentages) for binomial proportion k/n."""
    if n == 0:
        return (0.0, 0.0)
    z = 1.959963984540054
    p = k / n
    denom = 1.0 + (z * z) / n
    center = (p + (z * z) / (2.0 * n)) / denom
    half = (z / denom) * math.sqrt((p * (1.0 - p) + (z * z) / (4.0 * n)) / n)
    return (max(0.0, (center - half) * 100.0), min(100.0, (center + half) * 100.0))


def mcnemar_exact_p(b: int, c: int) -> float:
    """Two-sided exact McNemar's test p-value from discordant pair counts (b, c)."""
    n = b + c
    if n == 0:
        return 1.0
    k = min(b, c)
    # Exact two-sided binomial tail P(Binomial(n, 0.5) <= k) * 2
    tail = sum(math.comb(n, i) for i in range(k + 1)) / (2.0**n)
    return min(1.0, 2.0 * tail)


def format_m(m: float | None) -> str:
    if m is None:
        return "n/a"
    if m >= 10_000.0:
        return f"{m/1000.0:.1f}km"
    if m >= 1_000.0:
        return f"{m/1000.0:.2f}km"
    return f"{m:.1f}m"


def compute_ece_brier(pairs: list[tuple[float, float]], bins: int = 10) -> tuple[float | None, float | None]:
    """Compute 10-bin Expected Calibration Error (ECE) and Brier score from (confidence, correct_0_or_1)."""
    if not pairs:
        return None, None
    n = len(pairs)
    brier = sum((c - y) ** 2 for c, y in pairs) / n
    ece = 0.0
    for b_idx in range(bins):
        lo = b_idx / bins
        hi = (b_idx + 1) / bins
        bucket = [(c, y) for c, y in pairs if (lo <= c < hi) or (b_idx == bins - 1 and c == 1.0)]
        if not bucket:
            continue
        avg_c = sum(c for c, _ in bucket) / len(bucket)
        avg_y = sum(y for _, y in bucket) / len(bucket)
        ece += (len(bucket) / n) * abs(avg_c - avg_y)
    return ece, brier


def check_component_matches(exp: dict[str, Any], top: dict[str, Any]) -> dict[str, bool]:
    """CASS-style structured component verification from returned result label & fields."""
    label = (top.get("label") or "").lower()
    out: dict[str, bool] = {}

    hn = (exp.get("housenumber") or "").strip().lower()
    if hn:
        top_hn = (top.get("housenumber") or "").strip().lower()
        out["housenumber"] = (top_hn == hn) or bool(re.search(rf"(?<!\w){re.escape(hn)}(?!\w)", label))

    loc = (exp.get("locality") or "").strip().lower()
    if loc:
        out["locality"] = loc in label

    pc = (exp.get("postcode") or "").strip().lower()
    if pc:
        out["postcode"] = bool(re.search(rf"(?<!\d){re.escape(pc)}(?!\d)", label))

    return out


def evaluate_provider(
    queries: list[dict[str, Any]],
    responses: dict[str, tuple[list[dict[str, Any]], float]],
    top_k: int,
) -> dict[str, Any]:
    address_cats = {
        "parcel_exact",
        "clean_address",
        "light_typo",
        "moderate_mutation",
        "conflicting_city",
        "interpolation",
        "cross_street",
        "blind_urban_ca",
        "blind_suburban_ca",
        "blind_rural_ca",
        "blind_hawaii",
        "blind_multi_unit",
        "blind_noisy_messy",
        "blind_conflicting",
        "global_us_rooftop",
        "global_eu_rooftop",
        "global_americas_rooftop",
        "global_asia_oceania_rooftop",
        "global_uk_postcode",
        "global_messy_typo",
        "global_postal_conflict",
    }

    def empty_bucket() -> dict[str, Any]:
        return {
            "total": 0,
            "top1_pass": 0,
            "topk_pass": 0,
            "lt_10m": 0,
            "lt_25m": 0,
            "lt_50m": 0,
            "lt_100m": 0,
            "lt_250m": 0,
            "lt_500m": 0,
            "lt_1000m": 0,
            "lt_2500m": 0,
            "lt_10000m": 0,
            "miss": 0,
            "false_fallback": 0,
            "addr_total": 0,
            "mrr_sum": 0.0,
            "errors_m": [],
            "latencies": [],
            "cal_pairs": [],
            "comp_tot": defaultdict(int),
            "comp_hit": defaultdict(int),
        }

    overall_all = empty_bucket()
    overall_std = empty_bucket()  # excluding parcel_apn & unmatchable
    unmatchable_stats = {
        "total": 0,
        "abstained": 0,
        "honest_abstain_or_coarse": 0,
        "addr_hallucinated": 0,
        "by_subtype": defaultdict(lambda: {"total": 0, "abstained": 0, "addr_hallucinated": 0, "honest": 0}),
    }
    by_cat: dict[str, dict[str, Any]] = defaultdict(empty_bucket)

    for q in queries:
        cat = q["category"]
        results, ms = responses.get(q["id"], ([], 0.0))
        top_slice = results[:top_k]

        if q.get("unmatchable"):
            st = q.get("subtype", "other")
            unmatchable_stats["total"] += 1
            sub = unmatchable_stats["by_subtype"][st]
            sub["total"] += 1
            if not top_slice:
                unmatchable_stats["abstained"] += 1
                unmatchable_stats["honest_abstain_or_coarse"] += 1
                sub["abstained"] += 1
                sub["honest"] += 1
            else:
                top = top_slice[0]
                prec = top.get("precision", "coarse")
                conf = float(top.get("confidence", 0.5))
                # Hallucination = claiming an address/rooftop/parcel match on an unmatchable query
                # OR returning high confidence (>= 0.65) on non-geographic/gibberish/fictional text!
                hallucinated = (prec == "address") or (
                    st in ("gibberish", "non_location", "person_name", "fictional") and conf >= 0.65
                )
                if hallucinated:
                    unmatchable_stats["addr_hallucinated"] += 1
                    sub["addr_hallucinated"] += 1
                else:
                    unmatchable_stats["honest_abstain_or_coarse"] += 1
                    sub["honest"] += 1
            continue

        buckets = [overall_all, by_cat[cat]]
        if cat != "parcel_apn":
            buckets.append(overall_std)

        for b in buckets:
            b["total"] += 1
            b["latencies"].append(ms)
            if cat in address_cats:
                b["addr_total"] += 1

        if not top_slice:
            for b in buckets:
                b["miss"] += 1
                b["cal_pairs"].append((0.0, 0.0))
                if q.get("expected_components"):
                    for ck, cv in q["expected_components"].items():
                        if ck in ("housenumber", "locality", "postcode") and cv:
                            b["comp_tot"][ck] += 1
            continue

        errs = [
            haversine_m(q["expected_lat"], q["expected_lon"], r["lat"], r["lon"])
            for r in top_slice
        ]
        top1_err = errs[0]
        first_hit_rank = next((i + 1 for i, e in enumerate(errs) if e <= q["max_error_m"]), None)
        passed_top1 = top1_err <= q["max_error_m"]
        passed_topk = first_hit_rank is not None
        is_false_fb = (cat in address_cats) and (top1_err > 2500.0)
        top_conf = top_slice[0].get("confidence")
        comp_res = (
            check_component_matches(q["expected_components"], top_slice[0])
            if q.get("expected_components")
            else {}
        )

        for b in buckets:
            b["errors_m"].append(top1_err)
            if top_conf is not None:
                b["cal_pairs"].append((float(top_conf), 1.0 if passed_top1 else 0.0))
            for ck, hit in comp_res.items():
                b["comp_tot"][ck] += 1
                if hit:
                    b["comp_hit"][ck] += 1
            if passed_top1:
                b["top1_pass"] += 1
            if passed_topk:
                b["topk_pass"] += 1
                b["mrr_sum"] += 1.0 / first_hit_rank
            if top1_err <= 10.0:
                b["lt_10m"] += 1
            if top1_err <= 25.0:
                b["lt_25m"] += 1
            if top1_err <= 50.0:
                b["lt_50m"] += 1
            if top1_err <= 100.0:
                b["lt_100m"] += 1
            if top1_err <= 250.0:
                b["lt_250m"] += 1
            if top1_err <= 500.0:
                b["lt_500m"] += 1
            if top1_err <= 1000.0:
                b["lt_1000m"] += 1
            if top1_err <= 2500.0:
                b["lt_2500m"] += 1
            if top1_err <= 10000.0:
                b["lt_10000m"] += 1
            if is_false_fb:
                b["false_fallback"] += 1

    return {
        "all": overall_all,
        "std": overall_std,
        "by_cat": dict(by_cat),
        "unmatchable": unmatchable_stats,
    }


def pct_str(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def render_markdown_report(
    providers: list[str],
    evals: dict[str, dict[str, Any]],
    fixture_desc: str,
    query_count: int,
    top_k: int,
) -> str:
    lines: list[str] = []
    lines.append("# Geocoder Competitor Benchmark Report")
    lines.append("")
    lines.append(f"- **Benchmark:** {fixture_desc}")
    lines.append(f"- **Queries evaluated:** {query_count} (`top_k={top_k}`)")
    lines.append(f"- **Providers:** {', '.join(providers)}")
    lines.append("")

    lines.append("## Overall Summary (Standard Queries — Excluding APN/TMK)")
    lines.append("")
    lines.append(
        "| Provider | Queries | Top-1 Pass (95% CI) | Top-3 Pass | MRR | Miss | False Fallback (>2.5km) | p50 ms | p95 ms | Est. Cost / 1M |"
    )
    lines.append(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    )
    for p in providers:
        b = evals[p]["std"]
        n = b["total"]
        mrr = (b["mrr_sum"] / n) if n else 0.0
        lo, hi = wilson_ci_95(b["top1_pass"], n)
        cost = PROVIDER_COST_PER_1M_USD.get(p, "n/a")
        lines.append(
            f"| **{p}** | {n} | {pct_str(b['top1_pass'], n)} ({lo:.1f}–{hi:.1f}%) | {pct_str(b['topk_pass'], n)} "
            f"| {mrr:.3f} | {pct_str(b['miss'], n)} | {pct_str(b['false_fallback'], b['addr_total'])} "
            f"| {percentile(b['latencies'], 50):.1f} | {percentile(b['latencies'], 95):.1f} | {cost} |"
        )
    lines.append("")

    # Industry-standard Spatial Error CDF & Continuous Quantiles
    lines.append("## Spatial Error Distribution — CDF & Quantiles (Top-1, Standard Queries)")
    lines.append("")
    lines.append(
        "| Provider | ≤10m | ≤25m | ≤50m | ≤100m | ≤250m | ≤1km | ≤2.5km | Median (P50) | P75 | P90 | P95 |"
    )
    lines.append(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"
    )
    for p in providers:
        b = evals[p]["std"]
        n = b["total"]
        errs = b["errors_m"]
        p50 = percentile(errs, 50) if errs else None
        p75 = percentile(errs, 75) if errs else None
        p90 = percentile(errs, 90) if errs else None
        p95 = percentile(errs, 95) if errs else None
        lines.append(
            f"| **{p}** | {pct_str(b['lt_10m'], n)} | {pct_str(b['lt_25m'], n)} "
            f"| {pct_str(b['lt_50m'], n)} | {pct_str(b['lt_100m'], n)} | {pct_str(b['lt_250m'], n)} "
            f"| {pct_str(b['lt_1000m'], n)} | {pct_str(b['lt_2500m'], n)} "
            f"| {format_m(p50)} | {format_m(p75)} | {format_m(p90)} | {format_m(p95)} |"
        )
    lines.append("")

    # Per-category Top-1 pass comparison
    all_cats = sorted({c for p in providers for c in evals[p]["by_cat"].keys()})
    lines.append("## Per-Slice Top-1 Accuracy (Within Target Error)")
    lines.append("")
    header = "| Slice | Count | " + " | ".join(f"{p} Top-1" for p in providers) + " |"
    sep = "|---|---:|" + "|".join("---:" for _ in providers) + "|"
    lines.append(header)
    lines.append(sep)
    for cat in all_cats:
        cnt = evals[providers[0]]["by_cat"][cat]["total"]
        cells = []
        for p in providers:
            b = evals[p]["by_cat"][cat]
            cells.append(pct_str(b["top1_pass"], b["total"]))
        lines.append(f"| `{cat}` | {cnt} | " + " | ".join(cells) + " |")
    lines.append("")

    # Per-category <250m Top-1 comparison
    lines.append("## Per-Slice <250m Accuracy (Top-1)")
    lines.append("")
    header = "| Slice | Count | " + " | ".join(f"{p} <250m" for p in providers) + " |"
    lines.append(header)
    lines.append(sep)
    for cat in all_cats:
        cnt = evals[providers[0]]["by_cat"][cat]["total"]
        cells = []
        for p in providers:
            b = evals[p]["by_cat"][cat]
            cells.append(pct_str(b["lt_250m"], b["total"]))
        lines.append(f"| `{cat}` | {cnt} | " + " | ".join(cells) + " |")
    lines.append("")

    # Structured Component Accuracy (CASS-style) + Confidence Calibration (ECE / Brier)
    has_comps = any(evals[p]["std"]["comp_tot"] for p in providers)
    has_cal = any(evals[p]["std"]["cal_pairs"] for p in providers)
    if has_comps or has_cal:
        lines.append("## Structured Component Accuracy (CASS-Style) & Confidence Calibration")
        lines.append("")
        lines.append("| Provider | House# Match | Locality Match | Postcode Match | ECE (↓ better) | Brier Score (↓ better) |")
        lines.append("|---|---:|---:|---:|---:|---:|")
        for p in providers:
            b = evals[p]["std"]
            hn_s = pct_str(b["comp_hit"].get("housenumber", 0), b["comp_tot"].get("housenumber", 0))
            loc_s = pct_str(b["comp_hit"].get("locality", 0), b["comp_tot"].get("locality", 0))
            pc_s = pct_str(b["comp_hit"].get("postcode", 0), b["comp_tot"].get("postcode", 0))
            ece, brier = compute_ece_brier(b["cal_pairs"])
            ece_s = f"{ece:.3f}" if ece is not None else "n/a"
            brier_s = f"{brier:.3f}" if brier is not None else "n/a"
            lines.append(f"| **{p}** | {hn_s} | {loc_s} | {pc_s} | {ece_s} | {brier_s} |")
        lines.append("")

    # Negative / Unmatchable ("Abstention & Anti-Hallucination") Table
    if evals[providers[0]]["unmatchable"]["total"] > 0:
        subtypes = sorted(
            {st for p in providers for st in evals[p]["unmatchable"]["by_subtype"].keys()}
        )
        lines.append("## Negative / Unmatchable Slice (Abstention & Anti-Hallucination)")
        lines.append("")
        sub_headers = " | ".join(f"`{st}` Halluc." for st in subtypes)
        lines.append(
            f"| Provider | Queries | Pure Abstain (0 res) | Honest Abstain/Coarse | Hallucination FPR (↓) | {sub_headers} |"
        )
        lines.append("|---|---:|---:|---:|---:|" + "|".join("---:" for _ in subtypes) + "|")
        for p in providers:
            u = evals[p]["unmatchable"]
            n = u["total"]
            sub_cells = []
            for st in subtypes:
                s = u["by_subtype"].get(st, {"total": 0, "addr_hallucinated": 0})
                sub_cells.append(pct_str(s["addr_hallucinated"], s["total"]))
            lines.append(
                f"| **{p}** | {n} | {pct_str(u['abstained'], n)} | {pct_str(u['honest_abstain_or_coarse'], n)} "
                f"| {pct_str(u['addr_hallucinated'], n)} | " + " | ".join(sub_cells) + " |"
            )
        lines.append("")

    return "\n".join(lines)


def run_parser_self_tests() -> None:
    """Validate response parsers for Google Maps, Mapbox v6, HERE v1, and Pelias."""
    g_ok = parse_google_response(
        {
            "status": "OK",
            "results": [
                {
                    "formatted_address": "4865 Mission St, San Francisco, CA 94112, USA",
                    "geometry": {"location": {"lat": 37.72047, "lng": -122.43765}},
                }
            ],
        },
        limit=5,
    )
    assert len(g_ok) == 1 and abs(g_ok[0]["lat"] - 37.72047) < 1e-5
    assert parse_google_response({"status": "ZERO_RESULTS", "results": []}, 5) == []
    try:
        parse_google_response({"status": "REQUEST_DENIED", "error_message": "bad key"}, 5)
        raise AssertionError("expected FatalProviderError on REQUEST_DENIED")
    except FatalProviderError:
        pass
    try:
        parse_google_response({"status": "OVER_QUERY_LIMIT"}, 5)
        raise AssertionError("expected RetryableApiError on OVER_QUERY_LIMIT")
    except RetryableApiError:
        pass

    mb_ok = parse_mapbox_response(
        {
            "features": [
                {
                    "geometry": {"coordinates": [-122.43765, 37.72047]},
                    "properties": {"full_address": "4865 Mission St, San Francisco, California 94112"},
                }
            ]
        },
        limit=5,
    )
    assert len(mb_ok) == 1 and abs(mb_ok[0]["lon"] + 122.43765) < 1e-5

    here_ok = parse_here_response(
        {
            "items": [
                {
                    "title": "4865 Mission St, San Francisco, CA 94112, United States",
                    "position": {"lat": 37.72047, "lng": -122.43765},
                }
            ]
        },
        limit=5,
    )
    assert len(here_ok) == 1 and abs(here_ok[0]["lat"] - 37.72047) < 1e-5

    pel_ok = parse_pelias_response(
        {
            "features": [
                {
                    "geometry": {"coordinates": [-122.43765, 37.72047]},
                    "properties": {"label": "4865 Mission Street, San Francisco, CA, USA"},
                }
            ]
        },
        limit=5,
    )
    assert len(pel_ok) == 1 and "Mission Street" in pel_ok[0]["label"]
    print("All provider parser self-tests passed (google, mapbox, here, pelias).")


def main() -> None:
    load_dotenv()

    parser = argparse.ArgumentParser(description="Benchmark texspace against competing geocoders")
    parser.add_argument("--queries", type=Path, default=Path("eval/third_party_global_holdout.json"))
    parser.add_argument(
        "--providers",
        type=str,
        default="texspace,arcgis,nominatim,google,mapbox,here,pelias",
        help="Comma-separated list: texspace,arcgis,nominatim,census,photon,google,mapbox,here,pelias",
    )
    parser.add_argument("--texspace-bin", type=Path, default=Path("./target/release/texspace"))
    parser.add_argument("--texspace-db", type=Path, default=Path("data/global"))
    parser.add_argument("--texspace-txg-db", type=Path, default=Path("data/txg_planet_v4"))
    parser.add_argument("--threads", type=int, default=1, help="Worker threads for texspace batch (0 = all cores)")
    parser.add_argument("--cache", type=Path, default=Path("eval/cache/competitors_global.sqlite"))
    parser.add_argument("--per-category", type=int, default=None, help="Cap queries per slice (for fast API runs)")
    parser.add_argument("--exclude", type=str, default="", help="Comma-separated slices to exclude")
    parser.add_argument("--top-k", type=int, default=3)
    parser.add_argument("--report", type=Path, default=Path("eval/third_party_global_holdout_report.md"))
    parser.add_argument("--no-cache", action="store_true", help="Ignore cached responses for external providers")
    parser.add_argument(
        "--global-mode",
        action="store_true",
        help="Disable US country/region filters on external providers (auto-enabled for global benchmarks)",
    )
    parser.add_argument(
        "--skip-unconfigured",
        action="store_true",
        help="Skip providers whose API key / URL is not configured instead of exiting",
    )
    parser.add_argument("--self-test", action="store_true", help="Run provider parser self-tests and exit")
    args = parser.parse_args()

    if args.self_test:
        run_parser_self_tests()
        return

    fixture = json.loads(args.queries.read_text())
    global GLOBAL_MODE
    GLOBAL_MODE = bool(
        args.global_mode
        or "global" in args.queries.name.lower()
        or "global" in str(fixture.get("description", "")).lower()
    )
    if GLOBAL_MODE:
        print("[bench] GLOBAL_MODE active: external providers run worldwide with ZERO country/region bias", file=sys.stderr)
    exclude = {c.strip() for c in args.exclude.split(",") if c.strip()}
    queries = select_stratified(fixture["queries"], args.per_category, exclude)
    raw_providers = [p.strip().lower() for p in args.providers.split(",") if p.strip()]
    providers = [PROVIDER_ALIASES.get(p, p) for p in raw_providers]
    record_success = start_run(
        args.report, args.texspace_txg_db, args.texspace_bin,
        full_suite=(
            "texspace_txg" in providers and args.top_k == 3
            and len(queries) == len(fixture["queries"])
            and args.report.resolve() == args.queries.resolve().with_name(f"{args.queries.stem}_report.md")
        ),
    )
    cache = ResponseCache(args.cache)

    # Preflight credential check before firing API calls
    missing: list[tuple[str, str]] = []
    active_providers: list[str] = []
    for prov in providers:
        if prov not in ("texspace", "texspace_txg") and prov not in EXTERNAL_PROVIDERS:
            raise ValueError(f"Unknown provider: {prov}")
        miss = check_provider_credentials(prov)
        if miss is not None:
            # Allow running purely from cache if every query is already cached!
            all_cached = (not args.no_cache) and all(
                cache.get(prov, q["query"]) is not None for q in queries
            )
            if all_cached:
                active_providers.append(prov)
            else:
                missing.append((prov, miss))
        else:
            active_providers.append(prov)

    if missing:
        print("Missing credentials for requested providers:", file=sys.stderr)
        for prov, env_hint in missing:
            print(f"  - {prov:<8}: set {env_hint} (in shell env or .env)", file=sys.stderr)
        if not args.skip_unconfigured:
            print(
                "\nCopy .env.example to .env, add your keys (or pass --skip-unconfigured), and re-run.",
                file=sys.stderr,
            )
            sys.exit(2)
        print("Continuing with configured/cached providers:", ", ".join(active_providers), file=sys.stderr)
    providers = active_providers

    all_responses: dict[str, dict[str, tuple[list[dict[str, Any]], float]]] = {}

    def fetch_external_provider(prov: str) -> tuple[str, dict[str, tuple[list[dict[str, Any]], float]]]:
        fn, min_delay = EXTERNAL_PROVIDERS[prov]
        prov_res: dict[str, tuple[list[dict[str, Any]], float]] = {}
        cached_hits = 0
        fetched = 0
        errors = 0
        last_call = 0.0

        print(f"[{prov}] evaluating {len(queries)} queries (cache={args.cache})...", file=sys.stderr)
        for idx, q in enumerate(queries):
            if not args.no_cache:
                hit = cache.get(prov, q["query"])
                if hit is not None:
                    prov_res[q["id"]] = hit
                    cached_hits += 1
                    continue

            # Respect per-provider rate limits politely, with gentle backoff on transient 429/503
            ok = False
            last_err: Exception | None = None
            for attempt in range(3):
                wait = min_delay - (time.perf_counter() - last_call)
                if wait > 0:
                    time.sleep(wait)
                last_call = time.perf_counter()
                try:
                    results, ms = fn(q["query"], max(args.top_k, 5))
                    cache.put(prov, q["query"], results, ms)
                    prov_res[q["id"]] = (results, ms)
                    fetched += 1
                    ok = True
                    break
                except urllib.error.HTTPError as e:
                    if e.code in (401, 403):
                        raise FatalProviderError(f"[{prov}] HTTP {e.code} auth error: {e.reason}") from e
                    last_err = e
                    time.sleep(2.0 * (attempt + 1))
                except FatalProviderError:
                    raise
                except (RetryableApiError, urllib.error.URLError, TimeoutError, json.JSONDecodeError) as e:
                    last_err = e
                    time.sleep(2.0 * (attempt + 1))

            if not ok:
                errors += 1
                prov_res[q["id"]] = ([], 0.0)
                print(f"  [{prov}] error on {q['id']} ({q['query']!r}): {last_err}", file=sys.stderr)

            if (idx + 1) % 50 == 0:
                print(
                    f"  [{prov}] {idx+1}/{len(queries)} (cached={cached_hits}, fetched={fetched}, errors={errors})",
                    file=sys.stderr,
                )

        print(
            f"[{prov}] done: total={len(queries)} cached={cached_hits} fetched={fetched} errors={errors}",
            file=sys.stderr,
        )
        return prov, prov_res

    if "texspace" in providers:
        print(f"[texspace] running {len(queries)} queries via warm SQLite batch mode...", file=sys.stderr)
        all_responses["texspace"] = run_texspace_batch(args.texspace_bin, args.texspace_db, queries, args.top_k, args.threads)

    if "texspace_txg" in providers:
        print(f"[texspace_txg] running {len(queries)} queries via warm TXG batch mode...", file=sys.stderr)
        all_responses["texspace_txg"] = run_texspace_batch(args.texspace_bin, args.texspace_txg_db, queries, args.top_k, args.threads)

    ext_providers = [p for p in providers if p not in ("texspace", "texspace_txg")]
    if ext_providers:
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(ext_providers)) as pool:
            futs = [pool.submit(fetch_external_provider, p) for p in ext_providers]
            for fut in concurrent.futures.as_completed(futs):
                prov, res = fut.result()
                all_responses[prov] = res

    evals = {p: evaluate_provider(queries, all_responses[p], args.top_k) for p in providers}
    md = render_markdown_report(
        providers,
        evals,
        fixture.get("description", str(args.queries)),
        len(queries),
        args.top_k,
    )
    base_prov = "texspace" if "texspace" in all_responses else ("texspace_txg" if "texspace_txg" in all_responses else None)
    if base_prov is not None and len(providers) > 1:
        h2h = [f"## Head-to-Head vs `{base_prov}` (Standard Queries, Top-1 Pass + Exact McNemar Test)", ""]
        h2h.append(f"| Competitor | Both Pass | `{base_prov}` Only Pass | Competitor Only Pass | Both Fail | McNemar p-value |")
        h2h.append("|---|---:|---:|---:|---:|---:|")
        for p in providers:
            if p == base_prov:
                continue
            both_pass = tx_only = comp_only = both_fail = 0
            for q in queries:
                if q["category"] == "parcel_apn" or q.get("unmatchable"):
                    continue
                t_res, _ = all_responses[base_prov].get(q["id"], ([], 0.0))
                c_res, _ = all_responses[p].get(q["id"], ([], 0.0))
                t_ok = bool(t_res) and haversine_m(q["expected_lat"], q["expected_lon"], t_res[0]["lat"], t_res[0]["lon"]) <= q["max_error_m"]
                c_ok = bool(c_res) and haversine_m(q["expected_lat"], q["expected_lon"], c_res[0]["lat"], c_res[0]["lon"]) <= q["max_error_m"]
                if t_ok and c_ok:
                    both_pass += 1
                elif t_ok and not c_ok:
                    tx_only += 1
                elif not t_ok and c_ok:
                    comp_only += 1
                else:
                    both_fail += 1
            pval = mcnemar_exact_p(tx_only, comp_only)
            p_str = f"{pval:.2e}" if pval < 0.001 else f"{pval:.4f}"
            sig = " ***" if pval < 0.001 else (" **" if pval < 0.01 else (" *" if pval < 0.05 else ""))
            h2h.append(f"| **{p}** | {both_pass} | **{tx_only}** | {comp_only} | {both_fail} | {p_str}{sig} |")
        md = md + "\n" + "\n".join(h2h) + "\n"
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(md)
    record_success()
    print(md)
    print(f"\nSaved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
