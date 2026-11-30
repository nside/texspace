#!/usr/bin/env python3
"""
Build strictly independent, third-party global geocoding evaluation datasets
from public government & municipal open-data registries NEVER ingested into `texspace`:

  North America:
    - US (NYC): NYC DOHMH Restaurant Inspections (data.cityofnewyork.us)
    - US (Austin): City of Austin Public Health Inspections (data.austintexas.gov)
    - Canada (Vancouver): City of Vancouver Business Licences (opendata.vancouver.ca)
  South America:
    - Brazil (Sao Paulo): Prefeitura de Sao Paulo Municipal Schools (dados.prefeitura.sp.gov.br)
  Europe:
    - France (Nationwide): Ministere de l'Education Nationale School Directory (data.education.gouv.fr)
    - Netherlands (Nationwide): Kadaster PDOK BAG Locatieserver (api.pdok.nl)
    - Spain (Madrid): Ayuntamiento de Madrid Public Libraries (datos.madrid.es)
    - Switzerland (Basel): Canton Basel-Stadt Open Data (data.bs.ch)
    - UK (Nationwide + London): ONS Postcode Directory (api.postcodes.io) & TfL Stations (api.tfl.gov.uk)
  Asia:
    - Taiwan (Taipei): Taipei City Government Business Registry (data.taipei, Traditional Chinese)
  Oceania:
    - Australia (Melbourne): City of Melbourne Business Establishments (data.melbourne.vic.gov.au)
    - Australia (Brisbane): Brisbane City Council Park Locations (data.brisbane.qld.gov.au)

Produces two disjoint, deterministic 50/50 splits (seed=20261130):
  - `eval/third_party_global_dev.json`     (for error analysis & systemic debugging)
  - `eval/third_party_global_holdout.json` (kept strictly untouched for final scoring)
"""

from __future__ import annotations

import argparse
import csv
import hashlib
import io
import json
import math
import random
import re
import urllib.parse
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

SEED = 20261130
UA = "texspace-third-party-eval/0.2 (+https://github.com/nside/texspace)"


def fetch_cached(name: str, url: str, raw_dir: Path, refresh: bool = False) -> bytes:
    raw_dir.mkdir(parents=True, exist_ok=True)
    path = raw_dir / name
    if path.is_file() and not refresh:
        return path.read_bytes()
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "*/*"})
    with urllib.request.urlopen(req, timeout=25) as resp:
        data = resp.read()
    path.write_bytes(data)
    return data


def twd97_tm2_to_wgs84(x: float, y: float) -> tuple[float, float]:
    """Convert Taiwan TWD97 TM2 (EPSG:3826, central meridian 121E) to WGS84 (lat, lon)."""
    a = 6378137.0
    b = 6356752.314245
    lon0 = math.radians(121.0)
    k0 = 0.9999
    dx = 250000.0
    e = math.sqrt(1.0 - (b * b) / (a * a))
    e2 = (e * e) / (1.0 - e * e)

    x_adj = x - dx
    m = y / k0
    mu = m / (
        a
        * (
            1.0
            - e**2 / 4.0
            - 3.0 * e**4 / 64.0
            - 5.0 * e**6 / 256.0
        )
    )
    e1 = (1.0 - math.sqrt(1.0 - e * e)) / (1.0 + math.sqrt(1.0 - e * e))
    j1 = 3.0 * e1 / 2.0 - 27.0 * e1**3 / 32.0
    j2 = 21.0 * e1**2 / 16.0 - 55.0 * e1**4 / 32.0
    j3 = 151.0 * e1**3 / 96.0
    j4 = 1097.0 * e1**4 / 512.0

    fp = (
        mu
        + j1 * math.sin(2.0 * mu)
        + j2 * math.sin(4.0 * mu)
        + j3 * math.sin(6.0 * mu)
        + j4 * math.sin(8.0 * mu)
    )
    c1 = e2 * math.cos(fp) ** 2
    t1 = math.tan(fp) ** 2
    r1 = a * (1.0 - e * e) / ((1.0 - e * e * math.sin(fp) ** 2) ** 1.5)
    n1 = a / math.sqrt(1.0 - e * e * math.sin(fp) ** 2)
    d = x_adj / (n1 * k0)

    q1 = n1 * math.tan(fp) / r1
    q2 = d**2 / 2.0
    q3 = (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1**2 - 9.0 * e2) * d**4 / 24.0
    q4 = (
        61.0
        + 90.0 * t1
        + 298.0 * c1
        + 45.0 * t1**2
        - 3.0 * c1**2
        - 252.0 * e2
    ) * d**6 / 720.0
    lat = math.degrees(fp - q1 * (q2 - q3 + q4))

    q5 = d
    q6 = (1.0 + 2.0 * t1 + c1) * d**3 / 6.0
    q7 = (
        5.0
        - 2.0 * c1
        + 28.0 * t1
        - 3.0 * c1**2
        + 8.0 * e2
        + 24.0 * t1**2
    ) * d**5 / 120.0
    lon = math.degrees(lon0 + (q5 - q6 + q7) / math.cos(fp))
    return lat, lon


def clean_ws(s: str) -> str:
    return re.sub(r"\s+", " ", (s or "").strip())


def extract_leading_hn(s: str) -> str:
    m = re.match(r"^\s*(\d+[A-Za-z]?)\b", s or "")
    return m.group(1) if m else ""


def collect_us_nyc(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    url = (
        "https://data.cityofnewyork.us/resource/43nn-pn8j.json"
        "?$limit=600&$where=latitude%20IS%20NOT%20NULL%20AND%20longitude%20IS%20NOT%20NULL"
        "%20AND%20building%20IS%20NOT%20NULL%20AND%20street%20IS%20NOT%20NULL%20AND%20zipcode%20IS%20NOT%20NULL"
    )
    rows = json.loads(fetch_cached("us_nyc_dohmh.json", url, raw_dir, refresh))
    out, seen = [], set()
    for r in rows:
        bldg = clean_ws(str(r.get("building", "")))
        st = clean_ws(str(r.get("street", "")))
        boro = clean_ws(str(r.get("boro", "")))
        zc = clean_ws(str(r.get("zipcode", "")))[:5]
        try:
            lat, lon = float(r["latitude"]), float(r["longitude"])
        except Exception:
            continue
        if not (40.48 <= lat <= 40.93 and -74.27 <= lon <= -73.68):
            continue
        if not bldg or not st or not zc or boro in ("", "0", "Missing"):
            continue
        q = f"{bldg} {st}, {boro}, NY {zc}"
        key = q.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_us_nyc",
            "region": "US-NY",
            "source_agency": "NYC DOHMH (data.cityofnewyork.us)",
            "source_url": url,
            "query": q,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 250.0,
            "expected_components": {"housenumber": extract_leading_hn(bldg), "locality": boro, "postcode": zc},
        })
    return out


def collect_us_austin(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    url = "https://data.austintexas.gov/resource/ecmv-9xxi.json?$limit=600&$where=address%20IS%20NOT%20NULL"
    rows = json.loads(fetch_cached("us_austin_health.json", url, raw_dir, refresh))
    out, seen = [], set()
    for r in rows:
        addr = clean_ws(str(r.get("address", "")))
        zc = clean_ws(str(r.get("zip_code", "")))[:5]
        try:
            lat, lon = float(r["lat"]), float(r["lng"])
        except Exception:
            continue
        if not (30.05 <= lat <= 30.55 and -98.05 <= lon <= -97.50) or not addr:
            continue
        key = addr.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_us_austin",
            "region": "US-TX",
            "source_agency": "City of Austin Public Health (data.austintexas.gov)",
            "source_url": url,
            "query": addr,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 250.0,
            "expected_components": {"housenumber": extract_leading_hn(addr), "locality": "Austin", "postcode": zc},
        })
    return out


def collect_ca_vancouver(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    url = (
        "https://opendata.vancouver.ca/api/explore/v2.1/catalog/datasets/business-licences/records"
        "?limit=100&offset={off}&where=geom%20is%20not%20null%20and%20house%20is%20not%20null%20and%20street%20is%20not%20null"
    )
    rows = []
    for off in (0, 100, 200):
        d = json.loads(fetch_cached(f"ca_van_{off}.json", url.format(off=off), raw_dir, refresh))
        rows.extend(d.get("results", []))
    out, seen = [], set()
    for r in rows:
        house = clean_ws(str(r.get("house") or ""))
        st = clean_ws(str(r.get("street") or ""))
        city = clean_ws(str(r.get("city") or "Vancouver"))
        prov = clean_ws(str(r.get("province") or "BC"))
        pc = clean_ws(str(r.get("postalcode") or ""))
        gp = r.get("geo_point_2d") or {}
        lat, lon = gp.get("lat"), gp.get("lon")
        if lat is None or lon is None:
            continue
        if not (49.18 <= lat <= 49.32 and -123.27 <= lon <= -123.02):
            continue
        if not house or not st:
            continue
        q = f"{house} {st}, {city}, {prov} {pc}, Canada".replace("  ", " ")
        key = q.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_ca_vancouver",
            "region": "CA-BC",
            "source_agency": "City of Vancouver Business Licences (opendata.vancouver.ca)",
            "source_url": url.format(off=0),
            "query": q,
            "expected_lat": round(float(lat), 6),
            "expected_lon": round(float(lon), 6),
            "max_error_m": 250.0,
            "expected_components": {"housenumber": extract_leading_hn(house), "locality": city, "postcode": pc},
        })
    return out


def collect_fr_education(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    # Sample across multiple offsets for broad nationwide France coverage (urban & rural)
    base = (
        "https://data.education.gouv.fr/api/explore/v2.1/catalog/datasets/fr-en-annuaire-education/records"
        "?limit=100&offset={off}&where=position%20is%20not%20null%20and%20adresse_1%20is%20not%20null"
    )
    rows = []
    for off in (0, 500, 2000, 5000):
        d = json.loads(fetch_cached(f"fr_edu_{off}.json", base.format(off=off), raw_dir, refresh))
        rows.extend(d.get("results", []))
    out, seen = [], set()
    for r in rows:
        a1 = clean_ws(str(r.get("adresse_1") or ""))
        pc = clean_ws(str(r.get("code_postal") or ""))
        city = clean_ws(str(r.get("nom_commune") or ""))
        pos = r.get("position") or {}
        lat, lon = pos.get("lat"), pos.get("lon")
        if lat is None or lon is None:
            continue
        # Metropolitan France bbox
        if not (41.3 <= lat <= 51.2 and -5.2 <= lon <= 9.6):
            continue
        if not a1 or not pc or not city or not re.match(r"^\d+", a1):
            continue
        q = f"{a1}, {pc} {city}, France"
        key = q.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_fr_schools",
            "region": "FR",
            "source_agency": "Ministere de l'Education Nationale (data.education.gouv.fr)",
            "source_url": base.format(off=0),
            "query": q,
            "expected_lat": round(float(lat), 6),
            "expected_lon": round(float(lon), 6),
            "max_error_m": 250.0,
            "expected_components": {"housenumber": extract_leading_hn(a1), "locality": city, "postcode": pc},
        })
    return out


def collect_nl_pdok(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    # Sample across several Dutch municipalities from official Kadaster PDOK BAG
    cities = ["Amsterdam", "Rotterdam", "Utrecht", "Eindhoven", "Groningen", "Haarlem", "Leiden", "Delft"]
    out, seen = [], set()
    for city in cities:
        qstr = urllib.parse.quote(f"type:adres AND woonplaatsnaam:{city}")
        url = (
            f"https://api.pdok.nl/bzk/locatieserver/search/v3_1/free"
            f"?q={qstr}&rows=25&start=20&fl=weergavenaam,straatnaam,huisnummer,postcode,woonplaatsnaam,centroide_ll"
        )
        d = json.loads(fetch_cached(f"nl_pdok_{city.lower()}.json", url, raw_dir, refresh))
        for doc in d.get("response", {}).get("docs", []):
            disp = clean_ws(str(doc.get("weergavenaam") or ""))
            hn = str(doc.get("huisnummer") or "").strip()
            pc = clean_ws(str(doc.get("postcode") or ""))
            loc = clean_ws(str(doc.get("woonplaatsnaam") or city))
            pt = str(doc.get("centroide_ll") or "")
            m = re.match(r"POINT\(([-\d.]+)\s+([-\d.]+)\)", pt)
            if not m or not disp:
                continue
            lon, lat = float(m.group(1)), float(m.group(2))
            q = f"{disp}, Netherlands"
            key = q.lower()
            if key in seen:
                continue
            seen.add(key)
            out.append({
                "category": "tp_nl_kadaster",
                "region": "NL",
                "source_agency": "Kadaster PDOK BAG (api.pdok.nl)",
                "source_url": url,
                "query": q,
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 250.0,
                "expected_components": {"housenumber": hn, "locality": loc, "postcode": pc},
            })
    return out


def collect_es_madrid(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    urls = [
        ("es_madrid_libs.json", "https://datos.madrid.es/egob/catalogo/201747-0-bibliobuses-bibliotecas.json"),
        ("es_madrid_museums.json", "https://datos.madrid.es/egob/catalogo/201132-0-museos.json"),
        ("es_madrid_sports.json", "https://datos.madrid.es/egob/catalogo/200186-0-polideportivos.json"),
    ]
    out, seen = [], set()
    for fname, url in urls:
        try:
            d = json.loads(fetch_cached(fname, url, raw_dir, refresh))
        except Exception:
            continue
        for item in d.get("@graph", []):
            addr = item.get("address") or {}
            loc = item.get("location") or {}
            st = clean_ws(str(addr.get("street-address") or ""))
            pc = clean_ws(str(addr.get("postal-code") or ""))
            city = clean_ws(str(addr.get("locality") or "MADRID"))
            lat, lon = loc.get("latitude"), loc.get("longitude")
            if lat is None or lon is None or not st or not pc:
                continue
            q = f"{st}, {pc} {city.title()}, Spain"
            key = q.lower()
            if key in seen:
                continue
            seen.add(key)
            hn_m = re.search(r"\b(\d+)\s*$", st)
            out.append({
                "category": "tp_es_madrid",
                "region": "ES",
                "source_agency": "Ayuntamiento de Madrid (datos.madrid.es)",
                "source_url": url,
                "query": q,
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 250.0,
                "expected_components": {"housenumber": hn_m.group(1) if hn_m else "", "locality": "Madrid", "postcode": pc},
            })
    return out


def collect_uk_ons_and_tfl(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    # 1. London TfL Tube stations (real named transit landmarks with independent TfL coordinates)
    tfl_url = "https://api.tfl.gov.uk/StopPoint/Mode/tube"
    tfl = json.loads(fetch_cached("uk_tfl_tube.json", tfl_url, raw_dir, refresh))
    out, seen = [], set()
    for sp in tfl.get("stopPoints", []):
        name = clean_ws(str(sp.get("commonName") or ""))
        lat, lon = sp.get("lat"), sp.get("lon")
        if not name or lat is None or lon is None or "Underground Station" not in name:
            continue
        q = f"{name}, London, UK"
        key = q.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_uk_tfl_stations",
            "region": "GB",
            "source_agency": "Transport for London (api.tfl.gov.uk)",
            "source_url": tfl_url,
            "query": q,
            "expected_lat": round(float(lat), 6),
            "expected_lon": round(float(lon), 6),
            "max_error_m": 500.0,
            "expected_components": {"locality": "London"},
        })
    return out


def collect_au_melbourne_and_brisbane(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    out, seen = [], set()
    # 1. City of Melbourne Business Establishments
    mel_base = (
        "https://data.melbourne.vic.gov.au/api/explore/v2.1/catalog/datasets/"
        "business-establishments-with-address-and-industry-classification/records?limit=100&offset={off}"
    )
    for off in (0, 500, 1500):
        d = json.loads(fetch_cached(f"au_mel_{off}.json", mel_base.format(off=off), raw_dir, refresh))
        for r in d.get("results", []):
            addr = clean_ws(str(r.get("business_address") or ""))
            lat, lon = r.get("latitude"), r.get("longitude")
            if not addr or lat is None or lon is None:
                continue
            if not (-38.0 <= lat <= -37.7 and 144.8 <= lon <= 145.1):
                continue
            q = f"{addr}, VIC, Australia"
            key = q.lower()
            if key in seen:
                continue
            seen.add(key)
            pc_m = re.search(r"\b(\d{4})\b", addr)
            out.append({
                "category": "tp_au_civic",
                "region": "AU-VIC",
                "source_agency": "City of Melbourne Open Data (data.melbourne.vic.gov.au)",
                "source_url": mel_base.format(off=0),
                "query": q,
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 250.0,
                "expected_components": {
                    "housenumber": extract_leading_hn(addr),
                    "locality": "Melbourne",
                    "postcode": pc_m.group(1) if pc_m else "",
                },
            })

    # 2. Brisbane City Council Park Locations (suburbs across Greater Brisbane!)
    bri_base = (
        "https://data.brisbane.qld.gov.au/api/explore/v2.1/catalog/datasets/park-locations/records"
        "?limit=100&offset={off}&where=house_number%20is%20not%20null%20and%20street_address%20is%20not%20null"
    )
    for off in (0, 200):
        d = json.loads(fetch_cached(f"au_bri_{off}.json", bri_base.format(off=off), raw_dir, refresh))
        for r in d.get("results", []):
            hn = clean_ws(str(r.get("house_number") or ""))
            st = clean_ws(str(r.get("street_address") or ""))
            sub = clean_ws(str(r.get("suburb") or ""))
            pc = clean_ws(str(r.get("post_code") or ""))
            lat, lon = r.get("lat"), r.get("long")
            if not hn or not st or not sub or lat is None or lon is None:
                continue
            if not (-27.7 <= lat <= -27.2 and 152.7 <= lon <= 153.3):
                continue
            q = f"{hn} {st.title()}, {sub.title()}, QLD {pc}, Australia"
            key = q.lower()
            if key in seen:
                continue
            seen.add(key)
            out.append({
                "category": "tp_au_civic",
                "region": "AU-QLD",
                "source_agency": "Brisbane City Council (data.brisbane.qld.gov.au)",
                "source_url": bri_base.format(off=0),
                "query": q,
                "expected_lat": round(float(lat), 6),
                "expected_lon": round(float(lon), 6),
                "max_error_m": 400.0,  # parks can span 100-300m from street frontage
                "expected_components": {"housenumber": extract_leading_hn(hn), "locality": sub.title(), "postcode": pc},
            })
    return out


def collect_br_saopaulo(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    url = (
        "https://dados.prefeitura.sp.gov.br/dataset/8da55b0e-b385-4b54-9296-d0000014ddd5/"
        "resource/313d0bea-d2b5-468b-88b6-99412edacf20/download/escolas122025.csv"
    )
    raw = fetch_cached("br_sp_escolas.csv", url, raw_dir, refresh).decode("latin-1", errors="ignore")
    out, seen = [], set()
    reader = csv.DictReader(io.StringIO(raw), delimiter=";")
    for r in reader:
        if (r.get("SITUACAO") or "").strip().lower() != "ativa":
            continue
        end = clean_ws(r.get("ENDERECO") or "")
        num = clean_ws(r.get("NUMERO") or "")
        bairro = clean_ws(r.get("BAIRRO") or "")
        cep = clean_ws(r.get("CEP") or "")
        try:
            lat = int(clean_ws(r.get("LATITUDE") or "")) / 1e6
            lon = int(clean_ws(r.get("LONGITUDE") or "")) / 1e6
        except Exception:
            continue
        if not (-24.0 <= lat <= -23.3 and -46.9 <= lon <= -46.3):
            continue
        if not end or not num or not num[0].isdigit() or len(cep) != 8:
            continue
        cep_fmt = f"{cep[:5]}-{cep[5:]}"
        q = f"{end.title()}, {num}, {bairro.title()}, São Paulo, {cep_fmt}, Brazil"
        key = q.lower()
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_br_saopaulo",
            "region": "BR-SP",
            "source_agency": "Prefeitura de Sao Paulo (dados.prefeitura.sp.gov.br)",
            "source_url": url,
            "query": q,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 250.0,
            "expected_components": {"housenumber": extract_leading_hn(num), "locality": "São Paulo", "postcode": cep_fmt},
        })
    return out


def collect_tw_taipei(raw_dir: Path, refresh: bool) -> list[dict[str, Any]]:
    url = "https://data.taipei/api/v1/dataset/296acfa2-5d93-4706-ad58-e83cc951863c?scope=resourceAquire&limit=300"
    d = json.loads(fetch_cached("tw_taipei_biz.json", url, raw_dir, refresh))
    out, seen = [], set()
    for r in d.get("result", {}).get("results", []):
        addr = clean_ws(str(r.get("公司地址") or ""))
        try:
            x, y = float(r.get("addr_x", "")), float(r.get("addr_y", ""))
        except Exception:
            continue
        if not addr or x < 100000 or y < 2400000:
            continue
        lat, lon = twd97_tm2_to_wgs84(x, y)
        if not (24.95 <= lat <= 25.22 and 121.45 <= lon <= 121.67):
            continue
        key = addr
        if key in seen:
            continue
        seen.add(key)
        out.append({
            "category": "tp_tw_taipei_cjk",
            "region": "TW",
            "source_agency": "Taipei City Government Open Data (data.taipei)",
            "source_url": url,
            "query": addr,
            "expected_lat": round(lat, 6),
            "expected_lon": round(lon, 6),
            "max_error_m": 500.0,  # street/lane level in Taiwan without full rooftop open data
            "expected_components": {"locality": "臺北市"},
        })
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--raw-dir", default="eval/cache/third_party_raw")
    ap.add_argument("--dev-out", default="eval/third_party_global_dev.json")
    ap.add_argument("--holdout-out", default="eval/third_party_global_holdout.json")
    ap.add_argument("--refresh", action="store_true")
    args = ap.parse_args()

    raw_dir = Path(args.raw_dir)
    rng = random.Random(SEED)

    collectors = [
        ("US NYC", collect_us_nyc, 80),
        ("US Austin", collect_us_austin, 80),
        ("CA Vancouver", collect_ca_vancouver, 80),
        ("FR Schools", collect_fr_education, 100),
        ("NL Kadaster", collect_nl_pdok, 100),
        ("ES Madrid", collect_es_madrid, 80),
        ("UK TfL", collect_uk_ons_and_tfl, 80),
        ("AU Melbourne+Brisbane", collect_au_melbourne_and_brisbane, 100),
        ("BR Sao Paulo", collect_br_saopaulo, 100),
        ("TW Taipei CJK", collect_tw_taipei, 80),
    ]

    dev_queries: list[dict[str, Any]] = []
    holdout_queries: list[dict[str, Any]] = []

    for label, fn, cap in collectors:
        items = fn(raw_dir, args.refresh)
        rng.shuffle(items)
        chosen = items[:cap]
        half = len(chosen) // 2
        dev_slice = chosen[:half]
        hold_slice = chosen[half : half * 2]
        print(f"  {label:24s}: pool={len(items):4d} -> dev={len(dev_slice):3d}, holdout={len(hold_slice):3d}")
        dev_queries.extend(dev_slice)
        holdout_queries.extend(hold_slice)

    def write_split(path_str: str, split_name: str, items: list[dict[str, Any]]) -> None:
        for i, q in enumerate(items, 1):
            q = dict(q)
            q["id"] = f"tp_{split_name}_{q['category']}_{i:03d}"
            items[i - 1] = q
        payload_bytes = json.dumps(items, ensure_ascii=False, sort_keys=True).encode("utf-8")
        doc = {
            "description": (
                f"Strictly independent third-party global civic geocoding {split_name} suite "
                f"(seed={SEED}, {len(items)} queries across 9 countries & 5 continents, "
                f"zero records from Overture/OSM/OpenAddresses/GeoNames)"
            ),
            "seed": SEED,
            "sha256": hashlib.sha256(payload_bytes).hexdigest(),
            "counts_by_category": dict(Counter(q["category"] for q in items)),
            "queries": items,
        }
        Path(path_str).write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n")
        print(f"Wrote {path_str} ({len(items)} queries, sha256={doc['sha256'][:12]})")

    write_split(args.dev_out, "dev", dev_queries)
    write_split(args.holdout_out, "holdout", holdout_queries)


if __name__ == "__main__":
    main()
