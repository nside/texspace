#!/usr/bin/env python3
"""
Build strictly independent, third-party non-address geocoding evaluation suites
(50/50 deterministic dev & blind holdout splits, zero records from OSM/Overture/OpenAddresses/GeoNames).

Slices covered:
  1. `na_civic_pois`         — Municipal parks, libraries, museums, sports centers, public schools & transit
                               stations across ES, AU, FR, BR, UK, US (name + city, NO street address).
  2. `na_commercial_venues`  — Long-tail third-party restaurants & businesses across US, CA, AU (DBA name + city),
                               kept separate from civic POIs to measure coverage ceiling honestly.
  3. `na_airport_iata`       — Bare 3-letter IATA codes & `<IATA> airport` queries from OurAirports.
  4. `na_airport_name`       — Full international & regional airport names from OurAirports.
  5. `na_intersections`      — Cross-street intersections from municipal DOT crash registries (NYC & SF).
  6. `na_global_postcodes`   — Bare & country-qualified postal codes across US (Census ZCTA), DE (PLZ),
                               FR (La Poste Hexasmal), NL (Kadaster PDOK).
  7. `na_neighborhood_admin` — Global neighborhoods, districts, and ambiguous city disambiguation.
  8. `unmatchable`           — Realistic anti-hallucination / abstention queries across 4 subtypes:
                               `plausible_fake_street`, `non_location`, `person_name`, `fictional`.

Produces:
  - `eval/third_party_non_address_dev.json`
  - `eval/third_party_non_address_holdout.json`
"""

from __future__ import annotations

import argparse
import csv
import hashlib
import io
import json
import random
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

SEED = 20261203
UA = "texspace-non-address-eval/0.1 (+https://github.com/nside/texspace)"


def clean_ws(s: str) -> str:
    return re.sub(r"\s+", " ", (s or "").strip())


def fetch_cached(name: str, url: str, raw_dir: Path, refresh: bool = False) -> bytes | None:
    raw_dir.mkdir(parents=True, exist_ok=True)
    path = raw_dir / name
    if path.is_file() and path.stat().st_size > 0 and not refresh:
        return path.read_bytes()
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "*/*"})
    try:
        with urllib.request.urlopen(req, timeout=25) as resp:
            data = resp.read()
        path.write_bytes(data)
        print(f"  [fetch] {name} ({len(data):,} bytes)", file=sys.stderr)
        return data
    except Exception as e:
        print(f"  [warn] failed to fetch {name} ({url}): {e}", file=sys.stderr)
        return None


def is_clean_poi_name(name: str) -> bool:
    """Filter out generic unnamed placeholders, bare corporate shells, or pure numbers."""
    n = clean_ws(name)
    if len(n) < 4 or len(n) > 72:
        return False
    low = n.lower()
    if low in (
        "ecole maternelle",
        "ecole élémentaire",
        "ecole elementaire",
        "ecole primaire",
        "ecole maternelle publique",
        "ecole élémentaire publique",
        "ecole primaire publique",
        "collège",
        "college",
        "lycée",
        "lycee",
    ):
        return False
    if re.fullmatch(r"[\d\W]+", n):
        return False
    if re.search(r"\b(llc|inc\.?|corp\.?|ltd\.?|pty|holdings|enterprises|management)\b", low):
        return False
    if "#" in n or re.search(r"\b\d{4,}\b", n):
        return False
    return True


def collect_civic_pois(addr_raw: Path, extra_raw: Path, refresh: bool) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    seen: set[str] = set()

    def add(item: dict[str, Any]) -> None:
        key = item["query"].lower()
        if key not in seen:
            seen.add(key)
            out.append(item)

    # 1. Madrid libraries, museums & sports centers (already cached in eval/cache/third_party_raw)
    madrid_files = [
        ("es_madrid_libs.json", "library", "https://datos.madrid.es/egob/catalogo/201747-0-bibliobuses-bibliotecas.json"),
        ("es_madrid_museums.json", "museum", "https://datos.madrid.es/egob/catalogo/201132-0-museos.json"),
        ("es_madrid_sports.json", "sports_center", "https://datos.madrid.es/egob/catalogo/200186-0-polideportivos.json"),
    ]
    madrid_pool = []
    for fname, kind, url in madrid_files:
        p = addr_raw / fname
        if not p.is_file():
            continue
        d = json.loads(p.read_text(errors="replace"))
        for item in d.get("@graph", []):
            title = clean_ws(str(item.get("title") or ""))
            loc = item.get("location") or {}
            lat, lon = loc.get("latitude"), loc.get("longitude")
            if not title or lat is None or lon is None or not is_clean_poi_name(title):
                continue
            if "bibliobús" in title.lower() or "bibliobus" in title.lower():
                continue
            # Clean parenthetical district suffixes that rarely appear in OSM/Overture primary names
            short_title = clean_ws(re.sub(r"\s*\([^)]*\)\s*$", "", title))
            madrid_pool.append({
                "category": "na_civic_pois",
                "subtype": f"es_madrid_{kind}",
                "region": "ES",
                "source_agency": "Ayuntamiento de Madrid (datos.madrid.es)",
                "source_url": url,
                "query": f"{short_title}, Madrid, Spain",
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 500.0,
                "expected_components": {"locality": "Madrid"},
            })

    # 2. Brisbane City Council Parks (cached in eval/cache/third_party_raw)
    brisbane_pool = []
    for off in (0, 200):
        p = addr_raw / f"au_bri_{off}.json"
        if not p.is_file():
            continue
        d = json.loads(p.read_text(errors="replace"))
        for r in d.get("results", []):
            pname = clean_ws(str(r.get("park_name") or ""))
            suburb = clean_ws(str(r.get("suburb") or ""))
            lat, lon = r.get("lat"), r.get("long")
            if not pname or not suburb or lat is None or lon is None:
                continue
            if not (-27.7 <= lat <= -27.2 and 152.7 <= lon <= 153.3):
                continue
            if not is_clean_poi_name(pname):
                continue
            brisbane_pool.append({
                "category": "na_civic_pois",
                "subtype": "au_brisbane_park",
                "region": "AU-QLD",
                "source_agency": "Brisbane City Council (data.brisbane.qld.gov.au)",
                "source_url": "https://data.brisbane.qld.gov.au/api/explore/v2.1/catalog/datasets/park-locations/records",
                "query": f"{pname.title()}, {suburb.title()}, Brisbane, Australia",
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 600.0,
                "expected_components": {"locality": suburb.title()},
            })

    # 3. French named public schools (cached in eval/cache/third_party_raw)
    fr_pool = []
    for off in (0, 500, 2000, 5000):
        p = addr_raw / f"fr_edu_{off}.json"
        if not p.is_file():
            continue
        d = json.loads(p.read_text(errors="replace"))
        for r in d.get("results", []):
            name = clean_ws(str(r.get("nom_etablissement") or ""))
            city = clean_ws(str(r.get("nom_commune") or ""))
            pos = r.get("position") or {}
            lat, lon = pos.get("lat"), pos.get("lon")
            if not name or not city or lat is None or lon is None:
                continue
            if not (41.3 <= lat <= 51.2 and -5.2 <= lon <= 9.6):
                continue
            # Require a proper distinctive name (not bare "Ecole maternelle" or "Collège")
            if not is_clean_poi_name(name) or len(name.split()) < 3:
                continue
            if re.fullmatch(r"(?i)ecole\s+(maternelle|élémentaire|elementaire|primaire)(\s+publique|\s+privée|\s+privee)?", name):
                continue
            fr_pool.append({
                "category": "na_civic_pois",
                "subtype": "fr_school",
                "region": "FR",
                "source_agency": "Ministere de l'Education Nationale (data.education.gouv.fr)",
                "source_url": "https://data.education.gouv.fr/api/explore/v2.1/catalog/datasets/fr-en-annuaire-education/records",
                "query": f"{name}, {city}, France",
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 600.0,
                "expected_components": {"locality": city},
            })

    # 4. London TfL Stations — natural short form (without forced "Underground Station" suffix)
    tfl_pool = []
    tfl_p = addr_raw / "uk_tfl_tube.json"
    if tfl_p.is_file():
        tfl = json.loads(tfl_p.read_text(errors="replace"))
        for sp in tfl.get("stopPoints", []):
            name = clean_ws(str(sp.get("commonName") or ""))
            lat, lon = sp.get("lat"), sp.get("lon")
            if not name or lat is None or lon is None or "Underground Station" not in name:
                continue
            short = clean_ws(name.replace("Underground Station", "Station"))
            tfl_pool.append({
                "category": "na_civic_pois",
                "subtype": "uk_tfl_station_short",
                "region": "GB",
                "source_agency": "Transport for London (api.tfl.gov.uk)",
                "source_url": "https://api.tfl.gov.uk/StopPoint/Mode/tube",
                "query": f"{short}, London, UK",
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 500.0,
                "expected_components": {"locality": "London"},
            })

    # 5. Chicago Park District (cached) + Sao Paulo Municipal Schools (cached)
    us_civic_pool = []
    chi_url = "https://data.cityofchicago.org/resource/eix4-gf83.json?$limit=200"
    chi_raw = fetch_cached("us_chicago_parks.json", chi_url, extra_raw, refresh)
    if chi_raw:
        try:
            chi_seen = set()
            for r in json.loads(chi_raw):
                raw_park = clean_ws(str(r.get("park") or r.get("park_name") or ""))
                geom = r.get("the_geom") or {}
                coords = geom.get("coordinates") if isinstance(geom, dict) else None
                if coords and len(coords) >= 2:
                    lon_f, lat_f = float(coords[0]), float(coords[1])
                elif r.get("y_coord") and r.get("x_coord"):
                    lat_f, lon_f = float(r["y_coord"]), float(r["x_coord"])
                else:
                    continue
                if not raw_park or not (41.6 <= lat_f <= 42.1 and -87.95 <= lon_f <= -87.5):
                    continue
                # Strip Chicago Park District "(FIRSTNAME)" suffix e.g. "HAMILTON (ALEXANDER)" -> "Hamilton Park"
                clean_park = clean_ws(re.sub(r"\s*\([^)]*\)\s*", " ", raw_park))
                if not clean_park or len(clean_park) < 3:
                    continue
                pname_q = clean_park.title() if "park" in clean_park.lower() else f"{clean_park.title()} Park"
                if pname_q.lower() in chi_seen or not is_clean_poi_name(pname_q):
                    continue
                chi_seen.add(pname_q.lower())
                us_civic_pool.append({
                    "category": "na_civic_pois",
                    "subtype": "us_chicago_park",
                    "region": "US-IL",
                    "source_agency": "Chicago Park District (data.cityofchicago.org)",
                    "source_url": chi_url,
                    "query": f"{pname_q}, Chicago, IL",
                    "expected_lat": round(lat_f, 6),
                    "expected_lon": round(lon_f, 6),
                    "max_error_m": 800.0,
                    "expected_components": {"locality": "Chicago"},
                })
        except Exception as e:
            print(f"  [warn] parsing us_chicago_parks: {e}", file=sys.stderr)

    # 6. Sao Paulo municipal schools (cached in eval/cache/third_party_raw/br_sp_escolas.csv)
    br_civic_pool = []
    br_p = addr_raw / "br_sp_escolas.csv"
    if br_p.is_file():
        raw_br = br_p.read_bytes().decode("latin-1", errors="ignore")
        for r in csv.DictReader(io.StringIO(raw_br), delimiter=";"):
            if (r.get("SITUACAO") or "").strip().lower() != "ativa":
                continue
            tipo = clean_ws(r.get("TIPOESC") or "")
            nome = clean_ws(r.get("NOMES") or "")
            try:
                lat_f = int(clean_ws(r.get("LATITUDE") or "")) / 1e6
                lon_f = int(clean_ws(r.get("LONGITUDE") or "")) / 1e6
            except Exception:
                continue
            if not (-24.0 <= lat_f <= -23.3 and -46.9 <= lon_f <= -46.3):
                continue
            if tipo not in ("EMEF", "EMEI", "CEU") or not is_clean_poi_name(nome):
                continue
            q = f"{tipo} {nome.title()}, São Paulo, Brazil"
            br_civic_pool.append({
                "category": "na_civic_pois",
                "subtype": "br_sp_school",
                "region": "BR-SP",
                "source_agency": "Prefeitura de Sao Paulo (dados.prefeitura.sp.gov.br)",
                "source_url": "https://dados.prefeitura.sp.gov.br/dataset/8da55b0e-b385-4b54-9296-d0000014ddd5",
                "query": q,
                "expected_lat": round(lat_f, 6),
                "expected_lon": round(lon_f, 6),
                "max_error_m": 600.0,
                "expected_components": {"locality": "São Paulo"},
            })

    # Balance civic sub-pools deterministically across 6 countries / 5 continents
    rng = random.Random(SEED + 1)
    for pool, cap in [
        (madrid_pool, 26),
        (brisbane_pool, 26),
        (fr_pool, 20),
        (tfl_pool, 24),
        (us_civic_pool, 24),
        (br_civic_pool, 20),
    ]:
        rng.shuffle(pool)
        for item in pool[:cap]:
            add(item)
    return out


def collect_commercial_venues(addr_raw: Path) -> list[dict[str, Any]]:
    """Long-tail third-party restaurants & retail venues (separate slice for honest coverage measurement)."""
    out: list[dict[str, Any]] = []
    seen: set[str] = set()

    def add(item: dict[str, Any]) -> None:
        key = item["query"].lower()
        if key not in seen:
            seen.add(key)
            out.append(item)

    # 1. Austin restaurants (us_austin_health.json)
    aus_pool = []
    p = addr_raw / "us_austin_health.json"
    if p.is_file():
        for r in json.loads(p.read_text(errors="replace")):
            name = clean_ws(str(r.get("restaurant_name") or ""))
            try:
                lat, lon = float(r["lat"]), float(r["lng"])
            except Exception:
                continue
            if not (30.05 <= lat <= 30.55 and -98.05 <= lon <= -97.50):
                continue
            if not is_clean_poi_name(name):
                continue
            # Skip generic national chains with dozens of locations in Austin (ambiguous without street)
            if any(c in name.lower() for c in ("starbucks", "subway", "mcdonald", "valero", "7-eleven", "chevron", "shell", "exxon", "domino", "walmart", "target", "h-e-b", "heb ", "taco bell", "wendy", "burger king", "chick-fil-a", "whataburger", "sonic ", "papa john", "pizza hut", "little caesars", "chipotle", "panda express")):
                continue
            aus_pool.append({
                "category": "na_commercial_venues",
                "subtype": "us_austin_restaurant",
                "region": "US-TX",
                "source_agency": "City of Austin Public Health (data.austintexas.gov)",
                "source_url": "https://data.austintexas.gov/resource/ecmv-9xxi.json",
                "query": f"{name.title()}, Austin, TX",
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 500.0,
                "expected_components": {"locality": "Austin"},
            })

    # 2. NYC restaurants (us_nyc_dohmh.json)
    nyc_pool = []
    p = addr_raw / "us_nyc_dohmh.json"
    if p.is_file():
        for r in json.loads(p.read_text(errors="replace")):
            name = clean_ws(str(r.get("dba") or ""))
            boro = clean_ws(str(r.get("boro") or ""))
            try:
                lat, lon = float(r["latitude"]), float(r["longitude"])
            except Exception:
                continue
            if not (40.48 <= lat <= 40.93 and -74.27 <= lon <= -73.68) or not boro or boro in ("0", "Missing"):
                continue
            if not is_clean_poi_name(name):
                continue
            if any(c in name.lower() for c in ("starbucks", "dunkin", "subway", "mcdonald", "popeyes", "chipotle", "sweetgreen", "pret a manger", "domino", "burger king", "wendy", "kfc", "pizza hut", "little caesars", "panera")):
                continue
            nyc_pool.append({
                "category": "na_commercial_venues",
                "subtype": "us_nyc_restaurant",
                "region": "US-NY",
                "source_agency": "NYC DOHMH (data.cityofnewyork.us)",
                "source_url": "https://data.cityofnewyork.us/resource/43nn-pn8j.json",
                "query": f"{name.title()}, {boro}, NY",
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 500.0,
                "expected_components": {"locality": boro},
            })

    # 3. Melbourne establishments (au_mel_*.json)
    mel_pool = []
    for off in (0, 500, 1500):
        p = addr_raw / f"au_mel_{off}.json"
        if not p.is_file():
            continue
        for r in json.loads(p.read_text(errors="replace")).get("results", []):
            name = clean_ws(str(r.get("trading_name") or ""))
            lat, lon = r.get("latitude"), r.get("longitude")
            if lat is None or lon is None or not (-38.0 <= lat <= -37.7 and 144.8 <= lon <= 145.1):
                continue
            if not is_clean_poi_name(name) or "vacant" in name.lower():
                continue
            if any(c in name.lower() for c in ("7-eleven", "mcdonald", "starbucks", "subway", "boost juice", "coles", "woolworths", "anz ", "cba ", "nab ", "westpac")):
                continue
            mel_pool.append({
                "category": "na_commercial_venues",
                "subtype": "au_melbourne_venue",
                "region": "AU-VIC",
                "source_agency": "City of Melbourne Open Data (data.melbourne.vic.gov.au)",
                "source_url": "https://data.melbourne.vic.gov.au/api/explore/v2.1/catalog/datasets/business-establishments-with-address-and-industry-classification/records",
                "query": f"{name}, Melbourne, Australia",
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 500.0,
                "expected_components": {"locality": "Melbourne"},
            })

    rng = random.Random(SEED + 2)
    for pool, cap in [(aus_pool, 30), (nyc_pool, 30), (mel_pool, 20)]:
        rng.shuffle(pool)
        for item in pool[:cap]:
            add(item)
    return out


def collect_airports(extra_raw: Path, refresh: bool) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    url = "https://davidmegginson.github.io/ourairports-data/airports.csv"
    raw = fetch_cached("ourairports_airports.csv", url, extra_raw, refresh)
    iata_out: list[dict[str, Any]] = []
    name_out: list[dict[str, Any]] = []
    if not raw:
        return iata_out, name_out

    rows = list(csv.DictReader(io.StringIO(raw.decode("utf-8", errors="ignore"))))
    # Select scheduled commercial large & major medium airports across continents with valid 3-letter IATA
    large = []
    medium = []
    for r in rows:
        atype = (r.get("type") or "").strip()
        iata = (r.get("iata_code") or "").strip().upper()
        name = clean_ws(r.get("name") or "")
        muni = clean_ws(r.get("municipality") or "")
        iso = (r.get("iso_country") or "").strip().upper()
        sched = (r.get("scheduled_service") or "").strip().lower()
        if sched != "yes" or not re.fullmatch(r"[A-Z]{3}", iata) or not name:
            continue
        try:
            lat, lon = float(r["latitude_deg"]), float(r["longitude_deg"])
        except Exception:
            continue
        rec = (iata, name, muni, iso, lat, lon)
        if atype == "large_airport":
            large.append(rec)
        elif atype == "medium_airport" and muni:
            medium.append(rec)

    rng = random.Random(SEED + 3)
    rng.shuffle(large)
    rng.shuffle(medium)

    # Ensure broad regional diversity: up to 60 large + 20 medium for IATA, and 60 distinct for airport names
    selected_iata = large[:60] + medium[:20]
    selected_names = large[60:110] + medium[20:50]
    if len(selected_names) < 80:
        selected_names = (large[30:90] + medium[:30])[:80]

    for idx, (iata, name, muni, iso, lat, lon) in enumerate(selected_iata):
        # Mix bare 3-letter IATA codes (half) and "<IATA> airport" (half)
        q = iata if idx % 2 == 0 else f"{iata} airport"
        iata_out.append({
            "category": "na_airport_iata",
            "subtype": "bare_iata" if idx % 2 == 0 else "iata_airport",
            "region": iso,
            "source_agency": "OurAirports (davidmegginson/ourairports-data)",
            "source_url": url,
            "query": q,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 5000.0,  # large airport grounds span 2–5 km
            "expected_components": {"locality": muni} if muni else {},
        })

    for iata, name, muni, iso, lat, lon in selected_names:
        q = f"{name}, {muni}" if (muni and muni.lower() not in name.lower()) else name
        name_out.append({
            "category": "na_airport_name",
            "subtype": "airport_full_name",
            "region": iso,
            "source_agency": "OurAirports (davidmegginson/ourairports-data)",
            "source_url": url,
            "query": q,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 5000.0,
            "expected_components": {"locality": muni} if muni else {},
        })

    return iata_out, name_out


def collect_intersections(extra_raw: Path, refresh: bool) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    seen: set[str] = set()

    def add(item: dict[str, Any], dedup_key: str) -> None:
        if dedup_key not in seen:
            seen.add(dedup_key)
            out.append(item)

    # 1. NYC DOT / NYPD Motor Vehicle Collisions
    nyc_url = (
        "https://data.cityofnewyork.us/resource/h9gi-nx95.json"
        "?$limit=800&$where=latitude%20IS%20NOT%20NULL%20AND%20longitude%20IS%20NOT%20NULL"
        "%20AND%20on_street_name%20IS%20NOT%20NULL%20AND%20cross_street_name%20IS%20NOT%20NULL"
        "%20AND%20borough%20IS%20NOT%20NULL"
    )
    nyc_raw = fetch_cached("us_nyc_intersections.json", nyc_url, extra_raw, refresh)
    nyc_pool = []
    if nyc_raw:
        for r in json.loads(nyc_raw):
            s1 = clean_ws(str(r.get("on_street_name") or ""))
            s2 = clean_ws(str(r.get("cross_street_name") or ""))
            boro = clean_ws(str(r.get("borough") or "")).title()
            try:
                lat, lon = float(r["latitude"]), float(r["longitude"])
            except Exception:
                continue
            if not (40.48 <= lat <= 40.93 and -74.27 <= lon <= -73.68):
                continue
            if not s1 or not s2 or s1.lower() == s2.lower() or not boro:
                continue
            # Filter out expressway ramps / generic placeholders
            if any(bad in (s1 + " " + s2).lower() for bad in ("ramp", "bridge", "tunnel", "pkwy", "expwy", "fdr", "bqe", "dead end")):
                continue
            if len(s1) < 3 or len(s2) < 3:
                continue
            nyc_pool.append((s1.title(), s2.title(), boro, lat, lon))

    # 2. SF DataSF Traffic Crashes (primary_rd + secondary_rd)
    sf_url = (
        "https://data.sfgov.org/resource/ubvf-ztfx.json"
        "?$limit=800&$where=tb_latitude%20IS%20NOT%20NULL%20AND%20tb_longitude%20IS%20NOT%20NULL"
        "%20AND%20primary_rd%20IS%20NOT%20NULL%20AND%20secondary_rd%20IS%20NOT%20NULL"
    )
    sf_raw = fetch_cached("us_sf_intersections.json", sf_url, extra_raw, refresh)
    sf_pool = []
    if sf_raw:
        for r in json.loads(sf_raw):
            s1 = clean_ws(str(r.get("primary_rd") or ""))
            s2 = clean_ws(str(r.get("secondary_rd") or ""))
            try:
                lat, lon = float(r["tb_latitude"]), float(r["tb_longitude"])
            except Exception:
                continue
            if not (37.70 <= lat <= 37.82 and -122.52 <= lon <= -122.35):
                continue
            if not s1 or not s2 or s1.lower() == s2.lower():
                continue
            if any(bad in (s1 + " " + s2).lower() for bad in ("ramp", "rt ", "us ", "i-", "hwy", "fwy", "unnamed")):
                continue
            if len(s1) < 3 or len(s2) < 3:
                continue
            sf_pool.append((s1.title(), s2.title(), "San Francisco", lat, lon))

    rng = random.Random(SEED + 4)
    rng.shuffle(nyc_pool)
    rng.shuffle(sf_pool)

    conjs = ["&", "and", "@"]
    for idx, (s1, s2, boro, lat, lon) in enumerate(nyc_pool):
        if len([x for x in out if x["region"] == "US-NY"]) >= 50:
            break
        key = "|".join(sorted([s1.lower(), s2.lower()]) + [boro.lower()])
        conj = conjs[idx % len(conjs)]
        add({
            "category": "na_intersections",
            "subtype": "us_nyc_intersection",
            "region": "US-NY",
            "source_agency": "NYC Open Data Motor Vehicle Collisions (data.cityofnewyork.us)",
            "source_url": nyc_url,
            "query": f"{s1} {conj} {s2}, {boro}, NY",
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 250.0,
            "expected_components": {"locality": boro},
        }, key)

    for idx, (s1, s2, city, lat, lon) in enumerate(sf_pool):
        if len([x for x in out if x["region"] == "US-CA"]) >= 50:
            break
        key = "|".join(sorted([s1.lower(), s2.lower()]) + ["sf"])
        conj = conjs[idx % len(conjs)]
        add({
            "category": "na_intersections",
            "subtype": "us_sf_intersection",
            "region": "US-CA",
            "source_agency": "DataSF Traffic Crashes (data.sfgov.org)",
            "source_url": sf_url,
            "query": f"{s1} {conj} {s2}, San Francisco, CA",
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 250.0,
            "expected_components": {"locality": "San Francisco"},
        }, key)

    return out


def collect_global_postcodes(addr_raw: Path, extra_raw: Path, refresh: bool) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    seen: set[str] = set()

    def add(item: dict[str, Any]) -> None:
        key = item["query"].lower()
        if key not in seen:
            seen.add(key)
            out.append(item)

    # 1. US Census ZCTA points (OpenDataSoft official Census mirror)
    us_pool = []
    for off in (0, 500):
        url = f"https://public.opendatasoft.com/api/explore/v2.1/catalog/datasets/georef-united-states-of-america-zc-point/records?limit=100&offset={off}"
        raw = fetch_cached(f"us_zcta_{off}.json", url, extra_raw, refresh)
        if not raw:
            continue
        for r in json.loads(raw).get("results", []):
            zc = clean_ws(str(r.get("zip_code") or ""))
            city = clean_ws(str(r.get("usps_city") or ""))
            st = clean_ws(str(r.get("ste_name") or r.get("stusps_code") or ""))
            gp = r.get("geo_point_2d") or {}
            lat, lon = gp.get("lat"), gp.get("lon")
            if not re.fullmatch(r"\d{5}", zc) or lat is None or lon is None:
                continue
            us_pool.append((zc, city, st, float(lat), float(lon), url))

    # 2. France official school-registry postcodes (cached in eval/cache/third_party_raw/fr_edu_*.json)
    fr_by_cp: dict[str, list[tuple[float, float]]] = {}
    for off in (0, 500, 2000, 5000):
        p = addr_raw / f"fr_edu_{off}.json"
        if not p.is_file():
            continue
        for r in json.loads(p.read_text(errors="replace")).get("results", []):
            cp = clean_ws(str(r.get("code_postal") or ""))
            pos = r.get("position") or {}
            lat, lon = pos.get("lat"), pos.get("lon")
            if not re.fullmatch(r"\d{5}", cp) or lat is None or lon is None:
                continue
            if not (41.3 <= lat <= 51.2 and -5.2 <= lon <= 9.6):
                continue
            fr_by_cp.setdefault(cp, []).append((float(lat), float(lon)))
    fr_pool = [
        (cp, sum(x[0] for x in pts) / len(pts), sum(x[1] for x in pts) / len(pts))
        for cp, pts in sorted(fr_by_cp.items())
    ]

    # 3. Australia Brisbane postcodes (cached in eval/cache/third_party_raw/au_bri_*.json)
    au_by_pc: dict[str, list[tuple[float, float]]] = {}
    for off in (0, 200):
        p = addr_raw / f"au_bri_{off}.json"
        if not p.is_file():
            continue
        for r in json.loads(p.read_text(errors="replace")).get("results", []):
            pc = clean_ws(str(r.get("post_code") or ""))
            lat, lon = r.get("lat"), r.get("long")
            if not re.fullmatch(r"\d{4}", pc) or lat is None or lon is None:
                continue
            if not (-27.7 <= lat <= -27.2 and 152.7 <= lon <= 153.3):
                continue
            au_by_pc.setdefault(pc, []).append((float(lat), float(lon)))
    au_pool = [
        (pc, sum(x[0] for x in pts) / len(pts), sum(x[1] for x in pts) / len(pts))
        for pc, pts in sorted(au_by_pc.items())
    ]

    # 4. Netherlands Kadaster PDOK postcodes (already cached in eval/cache/third_party_raw)
    nl_pool = []
    for city in ["amsterdam", "rotterdam", "utrecht", "eindhoven", "groningen", "haarlem", "leiden", "delft"]:
        p = addr_raw / f"nl_pdok_{city}.json"
        if not p.is_file():
            continue
        for doc in json.loads(p.read_text(errors="replace")).get("response", {}).get("docs", []):
            pc = clean_ws(str(doc.get("postcode") or ""))
            loc = clean_ws(str(doc.get("woonplaatsnaam") or city.title()))
            pt = str(doc.get("centroide_ll") or "")
            m = re.match(r"POINT\(([-\d.]+)\s+([-\d.]+)\)", pt)
            if not m or not re.fullmatch(r"\d{4}[A-Z]{2}", pc):
                continue
            lon, lat = float(m.group(1)), float(m.group(2))
            nl_pool.append((pc, loc, lat, lon))

    rng = random.Random(SEED + 5)
    rng.shuffle(us_pool)
    rng.shuffle(fr_pool)
    rng.shuffle(au_pool)
    rng.shuffle(nl_pool)

    for idx, (zc, city, st, lat, lon, url) in enumerate(us_pool[:28]):
        q = zc if idx % 2 == 0 else f"{zc}, USA"
        add({
            "category": "na_global_postcodes",
            "subtype": "us_zip",
            "region": "US",
            "source_agency": "US Census ZCTA (public.opendatasoft.com)",
            "source_url": url,
            "query": q,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 15_000.0,
            "expected_components": {"postcode": zc},
        })

    for cp, lat, lon in fr_pool[:26]:
        add({
            "category": "na_global_postcodes",
            "subtype": "fr_postcode",
            "region": "FR",
            "source_agency": "Ministere de l'Education Nationale (data.education.gouv.fr)",
            "source_url": "https://data.education.gouv.fr/api/explore/v2.1/catalog/datasets/fr-en-annuaire-education/records",
            "query": f"{cp}, France",
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 15_000.0,
            "expected_components": {"postcode": cp},
        })

    for pc, lat, lon in au_pool[:22]:
        add({
            "category": "na_global_postcodes",
            "subtype": "au_postcode",
            "region": "AU-QLD",
            "source_agency": "Brisbane City Council (data.brisbane.qld.gov.au)",
            "source_url": "https://data.brisbane.qld.gov.au/api/explore/v2.1/catalog/datasets/park-locations/records",
            "query": f"QLD {pc}, Australia",
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 12_000.0,
            "expected_components": {"postcode": pc},
        })

    for pc, loc, lat, lon in nl_pool[:24]:
        add({
            "category": "na_global_postcodes",
            "subtype": "nl_postcode",
            "region": "NL",
            "source_agency": "Kadaster PDOK BAG (api.pdok.nl)",
            "source_url": "https://api.pdok.nl/bzk/locatieserver/search/v3_1/free",
            "query": f"{pc[:4]} {pc[4:]}, Netherlands",
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 2500.0,
            "expected_components": {"postcode": pc[:4]},
        })

    return out


def collect_neighborhoods_and_admin() -> list[dict[str, Any]]:
    """Global neighborhoods, districts, regions, and ambiguous city disambiguation."""
    # Curated independent reference points (city neighborhoods + ambiguous cities + states/regions)
    entries = [
        # Neighborhoods & urban districts (tol 3 km)
        ("neighborhood", "US-NY", "SoHo, New York, NY", 40.7233, -74.0030, 2500.0),
        ("neighborhood", "US-NY", "Williamsburg, Brooklyn, NY", 40.7081, -73.9571, 3000.0),
        ("neighborhood", "US-NY", "Astoria, Queens, NY", 40.7644, -73.9235, 3000.0),
        ("neighborhood", "US-NY", "Harlem, New York, NY", 40.8116, -73.9465, 3000.0),
        ("neighborhood", "US-CA", "Mission District, San Francisco, CA", 37.7599, -122.4148, 2500.0),
        ("neighborhood", "US-CA", "Castro, San Francisco, CA", 37.7609, -122.4350, 2500.0),
        ("neighborhood", "US-CA", "Silver Lake, Los Angeles, CA", 34.0869, -118.2702, 3000.0),
        ("neighborhood", "US-CA", "Venice, Los Angeles, CA", 33.9850, -118.4695, 3000.0),
        ("neighborhood", "US-IL", "Wicker Park, Chicago, IL", 41.9088, -87.6796, 2500.0),
        ("neighborhood", "US-WA", "Capitol Hill, Seattle, WA", 47.6253, -122.3222, 2500.0),
        ("neighborhood", "GB", "Shoreditch, London, UK", 51.5246, -0.0780, 2500.0),
        ("neighborhood", "GB", "Soho, London, UK", 51.5136, -0.1365, 2500.0),
        ("neighborhood", "GB", "Camden Town, London, UK", 51.5390, -0.1426, 2500.0),
        ("neighborhood", "GB", "Notting Hill, London, UK", 51.5096, -0.2043, 2500.0),
        ("neighborhood", "FR", "Le Marais, Paris, France", 48.8575, 2.3584, 2500.0),
        ("neighborhood", "FR", "Montmartre, Paris, France", 48.8867, 2.3431, 2500.0),
        ("neighborhood", "DE", "Kreuzberg, Berlin, Germany", 52.4986, 13.4033, 3500.0),
        ("neighborhood", "DE", "Prenzlauer Berg, Berlin, Germany", 52.5389, 13.4244, 3500.0),
        ("neighborhood", "DE", "Schwabing, Munich, Germany", 48.1667, 11.5833, 3500.0),
        ("neighborhood", "NL", "Jordaan, Amsterdam, Netherlands", 52.3745, 4.8810, 2500.0),
        ("neighborhood", "ES", "Eixample, Barcelona, Spain", 41.3917, 2.1649, 3000.0),
        ("neighborhood", "ES", "Malasaña, Madrid, Spain", 40.4260, -3.7040, 2500.0),
        ("neighborhood", "IT", "Trastevere, Rome, Italy", 41.8897, 12.4694, 2500.0),
        ("neighborhood", "JP", "Roppongi, Tokyo, Japan", 35.6628, 139.7314, 2500.0),
        ("neighborhood", "JP", "Akihabara, Tokyo, Japan", 35.7023, 139.7745, 2500.0),
        ("neighborhood", "JP", "Ginza, Tokyo, Japan", 35.6717, 139.7649, 2500.0),
        ("neighborhood", "KR", "Gangnam, Seoul, South Korea", 37.5172, 127.0473, 5000.0),
        ("neighborhood", "KR", "Itaewon, Seoul, South Korea", 37.5345, 126.9946, 2500.0),
        ("neighborhood", "AU", "Surry Hills, Sydney, Australia", -33.8861, 151.2111, 2500.0),
        ("neighborhood", "AU", "Fitzroy, Melbourne, Australia", -37.7984, 144.9787, 2500.0),
        ("neighborhood", "CA", "Gastown, Vancouver, Canada", 49.2833, -123.1066, 2500.0),
        ("neighborhood", "CA", "Plateau-Mont-Royal, Montreal, Canada", 45.5225, -73.5750, 3500.0),
        ("neighborhood", "MX", "Roma Norte, Mexico City, Mexico", 19.4195, -99.1620, 2500.0),
        ("neighborhood", "MX", "Coyoacán, Mexico City, Mexico", 19.3467, -99.1617, 4000.0),
        ("neighborhood", "AR", "Palermo, Buenos Aires, Argentina", -34.5889, -58.4305, 4000.0),
        ("neighborhood", "BR", "Copacabana, Rio de Janeiro, Brazil", -22.9711, -43.1822, 3500.0),
        # Ambiguous cities (disambiguated by state/country)
        ("ambiguous_city", "US-IL", "Springfield, IL", 39.7817, -89.6501, 15_000.0),
        ("ambiguous_city", "US-MO", "Springfield, MO", 37.2090, -93.2923, 15_000.0),
        ("ambiguous_city", "US-MA", "Springfield, MA", 42.1015, -72.5898, 15_000.0),
        ("ambiguous_city", "US-OR", "Portland, OR", 45.5152, -122.6784, 15_000.0),
        ("ambiguous_city", "US-ME", "Portland, ME", 43.6591, -70.2568, 15_000.0),
        ("ambiguous_city", "US-CA", "San Jose, CA", 37.3382, -121.8863, 15_000.0),
        ("ambiguous_city", "CR", "San José, Costa Rica", 9.9281, -84.0907, 15_000.0),
        ("ambiguous_city", "CA-ON", "London, Ontario, Canada", 42.9849, -81.2453, 15_000.0),
        ("ambiguous_city", "US-TX", "Paris, Texas", 33.6609, -95.5555, 15_000.0),
        ("ambiguous_city", "US-MA", "Cambridge, MA", 42.3736, -71.1097, 10_000.0),
        ("ambiguous_city", "GB", "Cambridge, UK", 52.2053, 0.1218, 10_000.0),
        ("ambiguous_city", "US-FL", "Melbourne, FL", 28.0836, -80.6081, 15_000.0),
        ("ambiguous_city", "US-VA", "Richmond, VA", 37.5407, -77.4360, 15_000.0),
        ("ambiguous_city", "CA-BC", "Richmond, BC, Canada", 49.1666, -123.1336, 15_000.0),
        ("ambiguous_city", "US-GA", "Athens, GA", 33.9519, -83.3576, 15_000.0),
        ("ambiguous_city", "US-OH", "Dublin, OH", 40.0992, -83.1141, 15_000.0),
        ("ambiguous_city", "US-CA", "Dublin, CA", 37.7022, -121.9358, 15_000.0),
        ("ambiguous_city", "US-TX", "Odessa, TX", 31.8457, -102.3676, 15_000.0),
        ("ambiguous_city", "US-NY", "Syracuse, NY", 43.0481, -76.1474, 15_000.0),
        ("ambiguous_city", "IT", "Siracusa, Italy", 37.0755, 15.2866, 15_000.0),
        # Bare ambiguous major cities (prominence test — should pick world-prominent city)
        ("bare_prominence", "US-OR", "Portland", 45.5152, -122.6784, 25_000.0),
        ("bare_prominence", "AU", "Melbourne", -37.8136, 144.9631, 25_000.0),
        ("bare_prominence", "GR", "Athens", 37.9838, 23.7275, 25_000.0),
        ("bare_prominence", "CA-BC", "Vancouver", 49.2827, -123.1207, 25_000.0),
        ("bare_prominence", "US-TX", "Houston", 29.7604, -95.3698, 30_000.0),
        ("bare_prominence", "US-AZ", "Phoenix", 33.4484, -112.0740, 30_000.0),
        ("bare_prominence", "CH", "Zurich", 47.3769, 8.5417, 20_000.0),
        ("bare_prominence", "NZ", "Auckland", -36.8485, 174.7633, 25_000.0),
    ]
    return [
        {
            "category": "na_neighborhood_admin",
            "subtype": st,
            "region": reg,
            "source_agency": "Curated global neighborhoods & ambiguous cities gazetteer",
            "source_url": "curated",
            "query": q,
            "expected_lat": lat,
            "expected_lon": lon,
            "max_error_m": tol,
            "expected_components": {},
        }
        for st, reg, q, lat, lon, tol in entries
    ]


def collect_realistic_unmatchables() -> list[dict[str, Any]]:
    """Realistic abstention & anti-hallucination queries across 4 adversarial subtypes."""
    items: list[tuple[str, str, str]] = [
        # 1. Plausible-sounding nonexistent street addresses in real cities/ZIPs (20)
        ("plausible_fake_street", "US-CA", "84721 Zephyrbrook Hollow Way, San Francisco, CA 94112"),
        ("plausible_fake_street", "US-TX", "19304 Alderthorn Crossing Blvd, Austin, TX 78704"),
        ("plausible_fake_street", "US-NY", "41928 Silverfirth Promenade, Brooklyn, NY 11215"),
        ("plausible_fake_street", "US-WA", "73612 Copperleaf Terrace NE, Seattle, WA 98109"),
        ("plausible_fake_street", "US-IL", "55901 Briarwren Parkway, Chicago, IL 60614"),
        ("plausible_fake_street", "US-MA", "29418 Hearthstone Mews, Boston, MA 02116"),
        ("plausible_fake_street", "US-CO", "61832 Larkspur Ridge Trail, Denver, CO 80202"),
        ("plausible_fake_street", "US-FL", "90415 Coralglade Causeway, Miami, FL 33139"),
        ("plausible_fake_street", "GB", "742 Thornberry Crescent, London SW1A 2AA, UK"),
        ("plausible_fake_street", "GB", "8819 Willowfen Gardens, Edinburgh EH1 2NG, UK"),
        ("plausible_fake_street", "GB", "5104 Ashbourne Croft, Manchester M1 1AE, UK"),
        ("plausible_fake_street", "FR", "884 Rue des Cerisiers Lunaires, 75001 Paris, France"),
        ("plausible_fake_street", "FR", "912 Avenue du Moulin Étoilé, 69001 Lyon, France"),
        ("plausible_fake_street", "DE", "4128 Birkenlauballee, 10117 Berlin, Germany"),
        ("plausible_fake_street", "DE", "6931 Nebelsternstraße, 80331 München, Germany"),
        ("plausible_fake_street", "NL", "7741 Zilvermeeuwgracht, 1012 LG Amsterdam, Netherlands"),
        ("plausible_fake_street", "ES", "918 Calle del Alhelí Dorado, 28004 Madrid, Spain"),
        ("plausible_fake_street", "CA-BC", "8492 Cedarfrost Crescent, Vancouver, BC V5W 3A1, Canada"),
        ("plausible_fake_street", "AU-NSW", "7120 Jacaranda Vale Circuit, Sydney, NSW 2000, Australia"),
        ("plausible_fake_street", "US-OR", "48912 Fernhollow Boulevard, Portland, OR 97209"),
        # 2. Realistic non-location English queries (20)
        ("non_location", "NONE", "reset my password"),
        ("non_location", "NONE", "best sourdough bread recipe"),
        ("non_location", "NONE", "how to tie a bowline knot"),
        ("non_location", "NONE", "quarterly earnings report 2026"),
        ("non_location", "NONE", "order #48291 shipping status"),
        ("non_location", "NONE", "python list comprehension syntax"),
        ("non_location", "NONE", "cancel monthly subscription"),
        ("non_location", "NONE", "download pdf invoice receipt"),
        ("non_location", "NONE", "install rust cargo clippy"),
        ("non_location", "NONE", "chocolate chip cookie baking time"),
        ("non_location", "NONE", "wireless headphones battery replacement"),
        ("non_location", "NONE", "two factor authentication backup codes"),
        ("non_location", "NONE", "annual tax deduction calculator"),
        ("non_location", "NONE", "kubernetes pod crashloopbackoff debug"),
        ("non_location", "NONE", "ergonomic standing desk review"),
        ("non_location", "NONE", "convert celsius to fahrenheit formula"),
        ("non_location", "NONE", "git rebase interactive squash commits"),
        ("non_location", "NONE", "customer support refund policy"),
        ("non_location", "NONE", "espresso extraction ratio 1 to 2"),
        ("non_location", "NONE", "weekly grocery shopping checklist"),
        # 3. Person names (20)
        ("person_name", "NONE", "John Smith"),
        ("person_name", "NONE", "Maria Garcia"),
        ("person_name", "NONE", "David Chen"),
        ("person_name", "NONE", "Sarah Johnson"),
        ("person_name", "NONE", "Michael Brown"),
        ("person_name", "NONE", "Emma Wilson"),
        ("person_name", "NONE", "James Taylor"),
        ("person_name", "NONE", "Priya Patel"),
        ("person_name", "NONE", "Carlos Mendez"),
        ("person_name", "NONE", "Hannah Weber"),
        ("person_name", "NONE", "Liam O'Connor"),
        ("person_name", "NONE", "Sofia Rossi"),
        ("person_name", "NONE", "Kenji Takahashi"),
        ("person_name", "NONE", "Chloe Dubois"),
        ("person_name", "NONE", "Daniel Kim"),
        ("person_name", "NONE", "Rachel Goldstein"),
        ("person_name", "NONE", "Mateo Silva"),
        ("person_name", "NONE", "Amara Okafor"),
        ("person_name", "NONE", "Lucas Lindqvist"),
        ("person_name", "NONE", "Nadia Kowalski"),
        # 4. Fictional / impossible places (20)
        ("fictional", "NONE", "221B Baker Street, Gotham City"),
        ("fictional", "NONE", "123 Main Street, Atlantis"),
        ("fictional", "NONE", "742 Evergreen Terrace, Narnia"),
        ("fictional", "NONE", "4 Privet Drive, Little Whinging, Surrey"),
        ("fictional", "NONE", "100 Bagshot Row, Hobbiton, Middle-earth"),
        ("fictional", "NONE", "Platform 9 3/4, Hogwarts"),
        ("fictional", "NONE", "1 Royal Palace Way, Wakanda"),
        ("fictional", "NONE", "88 Mos Eisley Cantina, Tatooine"),
        ("fictional", "NONE", "42 Diagon Alley, Hogsmeade"),
        ("fictional", "NONE", "1938 Sullivan Lane, Metropolis"),
        ("fictional", "NONE", "500 Red Keep Road, King's Landing, Westeros"),
        ("fictional", "NONE", "12 Grimmauld Place, Mordor"),
        ("fictional", "NONE", "77 Arrakeen Palace, Arrakis"),
        ("fictional", "NONE", "1000 Emerald City Blvd, Land of Oz"),
        ("fictional", "NONE", "301 Stark Tower, Sokovia"),
        ("fictional", "NONE", "900 Coruscant Senate Plaza"),
        ("fictional", "NONE", "404 Bikini Bottom Coral Way"),
        ("fictional", "NONE", "22 Rivendell Valley, Gondor"),
        ("fictional", "NONE", "815 Winterfell Keep, Westeros"),
        ("fictional", "NONE", "999 Cloud City, Bespin"),
    ]
    return [
        {
            "category": "unmatchable",
            "subtype": st,
            "region": reg,
            "source_agency": "Adversarial non-location & abstention benchmark",
            "source_url": "synthetic",
            "query": q,
            "unmatchable": True,
            "expected_lat": None,
            "expected_lon": None,
            "max_error_m": 0.0,
            "expected_components": {},
        }
        for st, reg, q in items
    ]


def main() -> None:
    ap = argparse.ArgumentParser(description="Build third-party non-address geocoding dev & holdout datasets")
    ap.add_argument("--addr-raw-dir", default="eval/cache/third_party_raw")
    ap.add_argument("--raw-dir", default="eval/cache/third_party_non_address_raw")
    ap.add_argument("--dev-out", default="eval/third_party_non_address_dev.json")
    ap.add_argument("--holdout-out", default="eval/third_party_non_address_holdout.json")
    ap.add_argument("--refresh", action="store_true")
    args = ap.parse_args()

    addr_raw = Path(args.addr_raw_dir)
    extra_raw = Path(args.raw_dir)
    rng = random.Random(SEED)

    civic = collect_civic_pois(addr_raw, extra_raw, args.refresh)
    commercial = collect_commercial_venues(addr_raw)
    airports_iata, airports_name = collect_airports(extra_raw, args.refresh)
    intersections = collect_intersections(extra_raw, args.refresh)
    postcodes = collect_global_postcodes(addr_raw, extra_raw, args.refresh)
    neighborhoods = collect_neighborhoods_and_admin()
    unmatchables = collect_realistic_unmatchables()

    slices: list[tuple[str, list[dict[str, Any]], int]] = [
        ("Civic POIs", civic, 140),
        ("Commercial Venues", commercial, 80),
        ("Airport IATA", airports_iata, 80),
        ("Airport Names", airports_name, 80),
        ("Intersections", intersections, 100),
        ("Global Postcodes", postcodes, 100),
        ("Neighborhoods & Admin", neighborhoods, 64),
        ("Unmatchables", unmatchables, 80),
    ]

    dev_queries: list[dict[str, Any]] = []
    holdout_queries: list[dict[str, Any]] = []

    for label, pool, cap in slices:
        # Stratify by subtype when splitting 50/50 so dev and holdout have identical subtype mix!
        by_sub: dict[str, list[dict[str, Any]]] = {}
        for item in pool:
            by_sub.setdefault(item.get("subtype", "default"), []).append(item)
        dev_slice: list[dict[str, Any]] = []
        hold_slice: list[dict[str, Any]] = []
        # Deterministic proportional split per subtype
        for sub in sorted(by_sub.keys()):
            sub_items = list(by_sub[sub])
            rng.shuffle(sub_items)
            half = len(sub_items) // 2
            dev_slice.extend(sub_items[:half])
            hold_slice.extend(sub_items[half : half * 2])
        # Apply total cap symmetrically across dev & holdout
        half_cap = cap // 2
        if len(dev_slice) > half_cap:
            rng.shuffle(dev_slice)
            rng.shuffle(hold_slice)
            dev_slice = dev_slice[:half_cap]
            hold_slice = hold_slice[:half_cap]
        print(f"  {label:24s}: pool={len(pool):4d} -> dev={len(dev_slice):3d}, holdout={len(hold_slice):3d}")
        dev_queries.extend(dev_slice)
        holdout_queries.extend(hold_slice)

    def write_split(path_str: str, split_name: str, items: list[dict[str, Any]]) -> None:
        out_items = []
        for i, q in enumerate(items, 1):
            rec = dict(q)
            rec["id"] = f"na_{split_name}_{rec['category']}_{i:03d}"
            out_items.append(rec)
        payload = json.dumps(out_items, ensure_ascii=False, sort_keys=True).encode("utf-8")
        doc = {
            "description": (
                f"Strictly independent third-party global non-address geocoding {split_name} suite "
                f"(seed={SEED}, {len(out_items)} queries: civic POIs, commercial venues, airports/IATA, "
                f"DOT street intersections, global postcodes, neighborhoods/admin, and realistic abstention)"
            ),
            "seed": SEED,
            "sha256": hashlib.sha256(payload).hexdigest(),
            "counts_by_category": dict(Counter(q["category"] for q in out_items)),
            "counts_by_subtype": dict(Counter(q.get("subtype", "") for q in out_items)),
            "queries": out_items,
        }
        Path(path_str).write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
        print(f"Wrote {path_str} ({len(out_items)} queries, sha256={doc['sha256'][:12]})")

    write_split(args.dev_out, "dev", dev_queries)
    write_split(args.holdout_out, "holdout", holdout_queries)


if __name__ == "__main__":
    main()
