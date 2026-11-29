#!/usr/bin/env python3
"""
Build an independent, strictly blind California + Hawaii holdout benchmark
(`eval/ca_hi_blind_holdout.json`) from authoritative government GIS datasets
NEVER ingested into `texspace3`:

  1. California Dept. of Education `SchoolSites2324` (official NCES Urban/Suburban/Rural locales, 58 counties)
  2. City of Los Angeles Building Permits (`data.lacity.org/resource/pi9x-tg5x.json`)
  3. DataSF Registered Business Locations (`data.sfgov.org/resource/g8m3-pdis.json`, real suites/units)
  4. Hawaii Dept. of Health OHCA Licensed Healthcare Facilities (`geodata.hawaii.gov`)
  5. Hawaii HHFDC Affordable Rental Housing Inventory (`geodata.hawaii.gov`, Oahu/Maui/Hawaii/Kauai)

Also appends a 30-query Negative / Unmatchable ("Abstention") slice (impossible house numbers,
fake streets, and gibberish) and structured ground-truth components (`housenumber`, `street`,
`locality`, `region`, `postcode`) for CASS-style component verification.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import random
import re
import urllib.request
from collections import defaultdict
from pathlib import Path
from typing import Any


SEED = 20261129
USER_AGENT = "texspace3-blind-eval/0.1 (+https://github.com/local/texspace3)"

SOURCES = {
    "ca_schools_urban": (
        "https://services3.arcgis.com/fdvHcZVgB2QSRNkL/arcgis/rest/services/SchoolSites2324/FeatureServer/0/query"
        "?where=Status%3D%27Active%27+AND+Locale+LIKE+%271%25%27"
        "&outFields=SchoolName,Street,City,Zip,CountyName,Latitude,Longitude,Locale"
        "&resultRecordCount=400&outSR=4326&f=json"
    ),
    "ca_schools_suburban": (
        "https://services3.arcgis.com/fdvHcZVgB2QSRNkL/arcgis/rest/services/SchoolSites2324/FeatureServer/0/query"
        "?where=Status%3D%27Active%27+AND+Locale+LIKE+%272%25%27"
        "&outFields=SchoolName,Street,City,Zip,CountyName,Latitude,Longitude,Locale"
        "&resultRecordCount=400&outSR=4326&f=json"
    ),
    "ca_schools_rural": (
        "https://services3.arcgis.com/fdvHcZVgB2QSRNkL/arcgis/rest/services/SchoolSites2324/FeatureServer/0/query"
        "?where=Status%3D%27Active%27+AND+(Locale+LIKE+%273%25%27+OR+Locale+LIKE+%274%25%27)"
        "&outFields=SchoolName,Street,City,Zip,CountyName,Latitude,Longitude,Locale"
        "&resultRecordCount=400&outSR=4326&f=json"
    ),
    "la_permits": (
        "https://data.lacity.org/resource/pi9x-tg5x.json"
        "?$limit=500&$where=lat%20IS%20NOT%20NULL%20AND%20primary_address%20IS%20NOT%20NULL%20AND%20zip_code%20IS%20NOT%20NULL"
    ),
    "sf_biz": (
        "https://data.sfgov.org/resource/g8m3-pdis.json"
        "?$limit=600&$where=location%20IS%20NOT%20NULL%20AND%20full_business_address%20IS%20NOT%20NULL%20AND%20state=%27CA%27"
    ),
    "hi_ohca": (
        "https://geodata.hawaii.gov/arcgis/rest/services/HumanHealthSafety/MapServer/3/query"
        "?where=1%3D1&outFields=name,address_addressline1,address_addresscity,address_addressstateorprovince,address_addresspostalcode"
        "&resultRecordCount=500&outSR=4326&f=json"
    ),
    "hi_housing": (
        "https://geodata.hawaii.gov/arcgis/rest/services/Infrastructure/MapServer/11/query"
        "?where=1%3D1&outFields=project,address,city,island&resultRecordCount=400&outSR=4326&f=json"
    ),
}

UNIT_RE = re.compile(
    r"\b(?:ste|suite|apt|apartment|unit|bldg|building|fl|floor|rm|room|#)\s*[a-z0-9\-]+",
    re.IGNORECASE,
)
PO_BOX_RE = re.compile(r"\bp\.?\s*o\.?\s*box\b", re.IGNORECASE)
LEADING_NUM_RE = re.compile(r"^(\d+[A-Za-z]?)\s+(.+)$")

WRONG_CITIES_CA = ["Oakland", "Daly City", "Burbank", "Santa Monica", "Chula Vista", "Davis", "Honolulu"]
WRONG_CITIES_HI = ["Kailua", "Kaneohe", "Hilo", "Lahaina", "Oakland"]


def fetch_cached_json(name: str, url: str, raw_dir: Path, refresh: bool = False) -> Any:
    raw_dir.mkdir(parents=True, exist_ok=True)
    path = raw_dir / f"{name}.json"
    if path.is_file() and not refresh:
        return json.loads(path.read_text())
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=25) as resp:
        raw = resp.read().decode("utf-8")
    path.write_text(raw)
    return json.loads(raw)


def clean_zip(z: Any) -> str:
    if z is None:
        return ""
    s = str(z).strip()
    if s.endswith(".0"):
        s = s[:-2]
    m = re.match(r"^(\d{5})", s)
    return m.group(1) if m else ""


def parse_street_parts(addr: str) -> tuple[str, str] | None:
    s = " ".join(addr.strip().split())
    if not s or PO_BOX_RE.search(s) or "&" in s or "/" in s:
        return None
    m = LEADING_NUM_RE.match(s)
    if not m:
        return None
    hnum, rest = m.group(1), m.group(2).strip()
    if len(hnum) > 6 or len(rest) < 4:
        return None
    # Reject range house numbers like "123-125 Main St"
    if rest.startswith("-") or rest.startswith("to "):
        return None
    return hnum, rest


def strip_unit(street: str) -> str:
    return " ".join(UNIT_RE.sub("", street).replace(",", " ").split()).strip()


def valid_ca(lat: float, lon: float) -> bool:
    return 32.4 <= lat <= 42.1 and -124.5 <= lon <= -114.0


def valid_hi(lat: float, lon: float) -> bool:
    return 18.8 <= lat <= 22.3 and -160.3 <= lon <= -154.7


def inject_typo(word: str, rng: random.Random) -> str:
    if len(word) < 5 or not word.isalpha():
        return word
    idx = rng.randint(1, len(word) - 2)
    op = rng.choice(["delete", "transpose", "duplicate", "sub"])
    if op == "delete":
        return word[:idx] + word[idx + 1 :]
    if op == "transpose" and idx + 1 < len(word) and word[idx] != word[idx + 1]:
        return word[:idx] + word[idx + 1] + word[idx] + word[idx + 2 :]
    if op == "duplicate":
        return word[: idx + 1] + word[idx] + word[idx + 1 :]
    subs = {"a": "e", "e": "a", "i": "e", "o": "u", "s": "z", "c": "s", "t": "d", "n": "m"}
    ch = word[idx].lower()
    rep = subs.get(ch, "e" if ch != "e" else "a")
    return word[:idx] + (rep.upper() if word[idx].isupper() else rep) + word[idx + 1 :]


def mutate_street(street: str, rng: random.Random) -> str:
    parts = street.split()
    skip = {"st", "st.", "ave", "ave.", "blvd", "blvd.", "dr", "dr.", "rd", "rd.", "ln", "ct", "way", "pl", "hwy", "n", "s", "e", "w", "north", "south", "east", "west"}
    cands = [i for i, w in enumerate(parts) if w.isalpha() and len(w) >= 5 and w.lower() not in skip]
    if not cands:
        cands = [i for i, w in enumerate(parts) if w.isalpha() and len(w) >= 5]
    if not cands:
        return street
    pick = max(cands, key=lambda i: len(parts[i]))
    parts[pick] = inject_typo(parts[pick], rng)
    return " ".join(parts)


def make_query_item(
    qid: str,
    cat: str,
    rec: dict[str, Any],
    query: str,
    max_error_m: float = 250.0,
) -> dict[str, Any]:
    return {
        "id": qid,
        "category": cat,
        "region": rec["state"],
        "source_dataset": rec["source_dataset"],
        "query": query,
        "expected_lat": round(rec["lat"], 6),
        "expected_lon": round(rec["lon"], 6),
        "max_error_m": max_error_m,
        "expected_components": {
            "housenumber": rec.get("housenumber", ""),
            "street": rec.get("street_clean", ""),
            "locality": rec.get("city", ""),
            "region": rec.get("state", ""),
            "postcode": rec.get("zip", ""),
        },
    }


def extract_ca_schools(data: dict[str, Any], bucket: str) -> list[dict[str, Any]]:
    out = []
    for feat in data.get("features", []):
        a = feat.get("attributes", {})
        g = feat.get("geometry") or {}
        lat = a.get("Latitude") or g.get("y")
        lon = a.get("Longitude") or g.get("x")
        if lat is None or lon is None:
            continue
        lat, lon = float(lat), float(lon)
        if not valid_ca(lat, lon):
            continue
        street_raw = (a.get("Street") or "").strip()
        city = (a.get("City") or "").strip()
        z = clean_zip(a.get("Zip"))
        name = (a.get("SchoolName") or "").strip()
        parsed = parse_street_parts(street_raw)
        if not parsed or not city or not z:
            continue
        hnum, rest = parsed
        out.append(
            {
                "source_dataset": f"cde_schools_{bucket}",
                "name": name,
                "housenumber": hnum,
                "street_raw": rest,
                "street_clean": strip_unit(rest),
                "has_unit": bool(UNIT_RE.search(rest)),
                "city": city,
                "state": "CA",
                "zip": z,
                "lat": lat,
                "lon": lon,
            }
        )
    return out


def extract_la_permits(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    out = []
    seen = set()
    for r in rows:
        try:
            lat, lon = float(r["lat"]), float(r["lon"])
        except (KeyError, ValueError, TypeError):
            continue
        if not (33.70 <= lat <= 34.35 and -118.68 <= lon <= -118.14):
            continue
        addr = (r.get("primary_address") or "").strip()
        z = clean_zip(r.get("zip_code"))
        parsed = parse_street_parts(addr)
        if not parsed or not z:
            continue
        hnum, rest = parsed
        key = (hnum, rest.lower(), z)
        if key in seen:
            continue
        seen.add(key)
        # Convert ALL CAPS permit street to Title Case on half, keep raw on half
        street_disp = rest.title() if len(out) % 2 == 0 else rest
        out.append(
            {
                "source_dataset": "lacity_building_permits",
                "name": "",
                "housenumber": hnum,
                "street_raw": street_disp,
                "street_clean": strip_unit(street_disp),
                "has_unit": bool(UNIT_RE.search(rest)),
                "city": "Los Angeles",
                "state": "CA",
                "zip": z,
                "lat": lat,
                "lon": lon,
            }
        )
    return out


def extract_sf_biz(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    out = []
    seen = set()
    for r in rows:
        loc = r.get("location") or {}
        coords = loc.get("coordinates") or []
        if len(coords) < 2:
            continue
        lon, lat = float(coords[0]), float(coords[1])
        if not valid_ca(lat, lon):
            continue
        addr = (r.get("full_business_address") or "").strip()
        city = (r.get("city") or "").strip()
        z = clean_zip(r.get("business_zip"))
        name = (r.get("dba_name") or "").strip()
        parsed = parse_street_parts(addr)
        if not parsed or not city or not z:
            continue
        hnum, rest = parsed
        # Filter obviously wrong city/coordinate mismatches (e.g. HQ address in LA with SF pin)
        if city.lower() == "san francisco" and not (37.70 <= lat <= 37.82 and -122.52 <= lon <= -122.35):
            continue
        key = (hnum, strip_unit(rest).lower(), z)
        if key in seen:
            continue
        seen.add(key)
        out.append(
            {
                "source_dataset": "datasf_registered_businesses",
                "name": name,
                "housenumber": hnum,
                "street_raw": rest,
                "street_clean": strip_unit(rest),
                "has_unit": bool(UNIT_RE.search(rest)),
                "city": city,
                "state": "CA",
                "zip": z,
                "lat": lat,
                "lon": lon,
            }
        )
    return out


def extract_hi_ohca(data: dict[str, Any]) -> list[dict[str, Any]]:
    out = []
    seen = set()
    for feat in data.get("features", []):
        a = feat.get("attributes", {})
        g = feat.get("geometry") or {}
        if "x" not in g or "y" not in g:
            continue
        lat, lon = float(g["y"]), float(g["x"])
        if not valid_hi(lat, lon):
            continue
        addr = (a.get("address_addressline1") or "").strip()
        city = (a.get("address_addresscity") or "").strip()
        z = clean_zip(a.get("address_addresspostalcode"))
        name = (a.get("name") or "").strip()
        parsed = parse_street_parts(addr)
        if not parsed or not city or not z:
            continue
        hnum, rest = parsed
        key = (hnum, strip_unit(rest).lower(), z)
        if key in seen:
            continue
        seen.add(key)
        out.append(
            {
                "source_dataset": "hi_doh_ohca_facilities",
                "name": name,
                "housenumber": hnum,
                "street_raw": rest,
                "street_clean": strip_unit(rest),
                "has_unit": bool(UNIT_RE.search(rest)),
                "city": city,
                "state": "HI",
                "zip": z,
                "lat": lat,
                "lon": lon,
            }
        )
    return out


def extract_hi_housing(data: dict[str, Any]) -> list[dict[str, Any]]:
    out = []
    seen = set()
    for feat in data.get("features", []):
        a = feat.get("attributes", {})
        g = feat.get("geometry") or {}
        if "x" not in g or "y" not in g:
            continue
        lat, lon = float(g["y"]), float(g["x"])
        if not valid_hi(lat, lon):
            continue
        addr = (a.get("address") or "").strip()
        city = (a.get("city") or "").strip()
        name = (a.get("project") or "").strip()
        parsed = parse_street_parts(addr)
        if not parsed or not city:
            continue
        hnum, rest = parsed
        key = (hnum, strip_unit(rest).lower(), city.lower())
        if key in seen:
            continue
        seen.add(key)
        out.append(
            {
                "source_dataset": "hi_hhfdc_housing",
                "name": name,
                "housenumber": hnum,
                "street_raw": rest,
                "street_clean": strip_unit(rest),
                "has_unit": bool(UNIT_RE.search(rest)),
                "city": city,
                "state": "HI",
                "zip": "",
                "lat": lat,
                "lon": lon,
            }
        )
    return out


def build_negative_unmatchables() -> list[dict[str, Any]]:
    """30 adversarial/unmatchable queries testing abstention & low-confidence honesty."""
    cases = [
        # 10 impossible house numbers on real CA + HI streets
        ("neg_impos_01", "CA", "999999 Mission St, San Francisco, CA 94112", "impossible_housenumber"),
        ("neg_impos_02", "CA", "888888 Wilshire Blvd, Los Angeles, CA 90017", "impossible_housenumber"),
        ("neg_impos_03", "CA", "777777 University Ave, Palo Alto, CA 94301", "impossible_housenumber"),
        ("neg_impos_04", "CA", "654321 Broadway, San Diego, CA 92101", "impossible_housenumber"),
        ("neg_impos_05", "CA", "555555 Market St, San Francisco, CA 94105", "impossible_housenumber"),
        ("neg_impos_06", "CA", "912345 Sunset Blvd, Los Angeles, CA 90028", "impossible_housenumber"),
        ("neg_impos_07", "CA", "808080 Telegraph Ave, Berkeley, CA 94704", "impossible_housenumber"),
        ("neg_impos_08", "HI", "777777 Kalakaua Ave, Honolulu, HI 96815", "impossible_housenumber"),
        ("neg_impos_09", "HI", "999888 Kamehameha Hwy, Kaneohe, HI 96744", "impossible_housenumber"),
        ("neg_impos_10", "HI", "666666 Ala Moana Blvd, Honolulu, HI 96814", "impossible_housenumber"),
        # 10 non-existent fake streets in real CA + HI cities
        ("neg_fake_01", "CA", "421 Zylophonix Blvd, San Francisco, CA 94110", "nonexistent_street"),
        ("neg_fake_02", "CA", "118 Quuxberry Terrace, Los Angeles, CA 90024", "nonexistent_street"),
        ("neg_fake_03", "CA", "702 Snorblatt Parkway, San Diego, CA 92103", "nonexistent_street"),
        ("neg_fake_04", "CA", "935 Vexillology Court, Sacramento, CA 95814", "nonexistent_street"),
        ("neg_fake_05", "CA", "210 Flummoxed Drive, Oakland, CA 94612", "nonexistent_street"),
        ("neg_fake_06", "CA", "504 Bamboozle Way, Palo Alto, CA 94301", "nonexistent_street"),
        ("neg_fake_07", "CA", "889 Jabberwocky Lane, San Jose, CA 95112", "nonexistent_street"),
        ("neg_fake_08", "HI", "315 Quuxberry Road, Honolulu, HI 96814", "nonexistent_street"),
        ("neg_fake_09", "HI", "610 Zylophonix Place, Kailua, HI 96734", "nonexistent_street"),
        ("neg_fake_10", "HI", "442 Snorblatt Street, Hilo, HI 96720", "nonexistent_street"),
        # 10 non-geographic gibberish / junk strings
        ("neg_junk_01", "CA", "asdfghjkl qwertyuiop zxcvbnm", "gibberish"),
        ("neg_junk_02", "CA", "order #48291 pending shipment", "gibberish"),
        ("neg_junk_03", "CA", "N/A TBD unknown address", "gibberish"),
        ("neg_junk_04", "CA", "99999 00000 1234567890", "gibberish"),
        ("neg_junk_05", "CA", "test user please ignore", "gibberish"),
        ("neg_junk_06", "CA", "http://example.com/checkout/cart", "gibberish"),
        ("neg_junk_07", "CA", "billing_address_null_ref_004", "gibberish"),
        ("neg_junk_08", "HI", "xyzzy plugh abracadabra", "gibberish"),
        ("neg_junk_09", "CA", "12345 Nowhere Street, Atlantis, ZZ 00000", "gibberish"),
        ("neg_junk_10", "CA", "--- /// *** ###", "gibberish"),
    ]
    return [
        {
            "id": qid,
            "category": "negative_unmatchable",
            "subtype": subtype,
            "region": reg,
            "source_dataset": "adversarial_unmatchable",
            "query": q,
            "expected_lat": 0.0,
            "expected_lon": 0.0,
            "max_error_m": 0.0,
            "unmatchable": True,
        }
        for qid, reg, q, subtype in cases
    ]


def main() -> None:
    parser = argparse.ArgumentParser(description="Fetch & build blind CA+HI holdout benchmark")
    parser.add_argument("--raw-dir", type=Path, default=Path("data/holdout"))
    parser.add_argument("--out", type=Path, default=Path("eval/ca_hi_blind_holdout.json"))
    parser.add_argument("--seed", type=int, default=SEED)
    parser.add_argument("--refresh", action="store_true", help="Re-download raw holdout sources")
    args = parser.parse_args()

    rng = random.Random(args.seed)

    raw = {name: fetch_cached_json(name, url, args.raw_dir, args.refresh) for name, url in SOURCES.items()}

    urban_schools = extract_ca_schools(raw["ca_schools_urban"], "urban")
    suburban_schools = extract_ca_schools(raw["ca_schools_suburban"], "suburban")
    rural_schools = extract_ca_schools(raw["ca_schools_rural"], "rural")
    la_permits = extract_la_permits(raw["la_permits"])
    sf_biz = extract_sf_biz(raw["sf_biz"])
    hi_ohca = extract_hi_ohca(raw["hi_ohca"])
    hi_housing = extract_hi_housing(raw["hi_housing"])

    for pool in (urban_schools, suburban_schools, rural_schools, la_permits, sf_biz, hi_ohca, hi_housing):
        rng.shuffle(pool)

    print(
        f"Cleaned pools: urban_schools={len(urban_schools)} suburban_schools={len(suburban_schools)} "
        f"rural_schools={len(rural_schools)} la_permits={len(la_permits)} sf_biz={len(sf_biz)} "
        f"hi_ohca={len(hi_ohca)} hi_housing={len(hi_housing)}"
    )

    used_keys: set[tuple[str, str, str]] = set()

    def take_unique(pool: list[dict[str, Any]], n: int, pred=None) -> list[dict[str, Any]]:
        res = []
        for rec in pool:
            if pred and not pred(rec):
                continue
            k = (rec["housenumber"], rec["street_clean"].lower(), rec["city"].lower())
            if k in used_keys:
                continue
            used_keys.add(k)
            res.append(rec)
            if len(res) >= n:
                break
        return res

    queries: list[dict[str, Any]] = []

    # 1. blind_urban_ca (40: 20 LA Building Permits + 20 CDE Urban Schools)
    urban_pick = take_unique(la_permits, 20) + take_unique(urban_schools, 20)
    for i, rec in enumerate(urban_pick):
        q = f"{rec['housenumber']} {rec['street_clean']}, {rec['city']}, CA {rec['zip']}"
        queries.append(make_query_item(f"blind_urban_ca_{i+1:03d}", "blind_urban_ca", rec, q, 250.0))

    # 2. blind_suburban_ca (35: 25 CDE Suburban Schools + 10 Bay Area non-SF Businesses)
    sub_pick = take_unique(suburban_schools, 25) + take_unique(
        sf_biz, 10, pred=lambda r: r["city"].lower() != "san francisco" and not r["has_unit"]
    )
    for i, rec in enumerate(sub_pick):
        q = f"{rec['housenumber']} {rec['street_clean']}, {rec['city']}, CA {rec['zip']}"
        queries.append(make_query_item(f"blind_suburban_ca_{i+1:03d}", "blind_suburban_ca", rec, q, 250.0))

    # 3. blind_rural_ca (35: CDE Town + Rural Schools across California counties)
    rural_pick = take_unique(rural_schools, 35)
    for i, rec in enumerate(rural_pick):
        q = f"{rec['housenumber']} {rec['street_clean']}, {rec['city']}, CA {rec['zip']}"
        queries.append(make_query_item(f"blind_rural_ca_{i+1:03d}", "blind_rural_ca", rec, q, 500.0))

    # 4. blind_hawaii (40: 25 OHCA Healthcare Facilities + 15 HHFDC Housing across Oahu/Maui/Big Island/Kauai)
    hi_pick = take_unique(hi_ohca, 25, pred=lambda r: not r["has_unit"]) + take_unique(hi_housing, 15)
    for i, rec in enumerate(hi_pick):
        zpart = f" {rec['zip']}" if rec["zip"] else ""
        q = f"{rec['housenumber']} {rec['street_clean']}, {rec['city']}, HI{zpart}"
        queries.append(make_query_item(f"blind_hawaii_{i+1:03d}", "blind_hawaii", rec, q, 350.0))

    # 5. blind_multi_unit (35: real addresses containing Suite/Apt/Ste/# + synthetic realistic suites on real blind addrs)
    unit_real = take_unique(sf_biz, 20, pred=lambda r: r["has_unit"]) + take_unique(
        hi_ohca, 10, pred=lambda r: r["has_unit"]
    )
    unit_extra = take_unique(la_permits, 35 - len(unit_real))
    unit_tags = ["Suite 200", "Apt 4B", "Ste 101", "Unit B", "#305", "Floor 2", "Bldg C"]
    for i, rec in enumerate(unit_real + unit_extra):
        st = rec["street_raw"] if rec["has_unit"] else f"{rec['street_clean']} {unit_tags[i % len(unit_tags)]}"
        q = f"{rec['housenumber']} {st}, {rec['city']}, {rec['state']} {rec['zip']}".strip()
        queries.append(make_query_item(f"blind_unit_{i+1:03d}", "blind_multi_unit", rec, q, 250.0))

    # 6. blind_noisy_messy (40: real mutations on fresh blind CA + HI addresses)
    noisy_pick = (
        take_unique(la_permits, 15)
        + take_unique(urban_schools, 10)
        + take_unique(suburban_schools, 5)
        + take_unique(hi_ohca, 10)
    )
    for i, rec in enumerate(noisy_pick):
        st_mut = mutate_street(rec["street_clean"], rng)
        pat = i % 4
        if pat == 0:
            q = f"{rec['housenumber']} {st_mut} {rec['city']} {rec['state']} {rec['zip']}"
        elif pat == 1:
            q = f"{rec['zip']} {rec['city']} {rec['housenumber']} {st_mut}"
        elif pat == 2:
            q = f"near {rec['housenumber']} {st_mut} in {rec['city']} {rec['zip']}"
        else:
            q = f"{st_mut} {rec['housenumber']} {rec['city']} {rec['state']} {rec['zip']}"
        queries.append(make_query_item(f"blind_noisy_{i+1:03d}", "blind_noisy_messy", rec, q, 300.0))

    # 7. blind_conflicting (30: fresh blind CA + HI addresses paired with wrong city alongside valid ZIP)
    conf_pick = (
        take_unique(la_permits, 10)
        + take_unique(urban_schools, 10)
        + take_unique(hi_ohca, 10)
    )
    for i, rec in enumerate(conf_pick):
        pool_wrong = WRONG_CITIES_CA if rec["state"] == "CA" else WRONG_CITIES_HI
        wrong = next(w for w in pool_wrong[i % len(pool_wrong) :] + pool_wrong if w.lower() != rec["city"].lower())
        q = f"{rec['housenumber']} {rec['street_clean']} {rec['zip']} {wrong}"
        queries.append(make_query_item(f"blind_conflict_{i+1:03d}", "blind_conflicting", rec, q, 300.0))

    # 8. blind_poi_named (15: real named California schools & Hawaii healthcare facilities)
    poi_pick = take_unique(urban_schools, 10, pred=lambda r: len(r["name"]) >= 8) + take_unique(
        hi_ohca, 5, pred=lambda r: len(r["name"]) >= 8 and not r["name"][0].isdigit()
    )
    for i, rec in enumerate(poi_pick):
        q = f"{rec['name']}, {rec['city']}, {rec['state']}"
        queries.append(make_query_item(f"blind_poi_{i+1:03d}", "blind_poi_named", rec, q, 500.0))

    # 9. negative_unmatchable (30: abstention & anti-hallucination stress slice)
    queries.extend(build_negative_unmatchables())

    by_cat: dict[str, int] = defaultdict(int)
    by_src: dict[str, int] = defaultdict(int)
    for q in queries:
        by_cat[q["category"]] += 1
        by_src[q["source_dataset"]] += 1

    canonical_json = json.dumps(queries, sort_keys=True, ensure_ascii=False)
    sha256 = hashlib.sha256(canonical_json.encode("utf-8")).hexdigest()

    fixture = {
        "description": (
            f"Strictly blind third-party CA+HI holdout benchmark (seed={args.seed}, {len(queries)} queries) "
            "— sourced from CDE Schools, LA Building Permits, DataSF Businesses, HI DOH OHCA & HI HHFDC "
            "(zero records ingested into texspace3)"
        ),
        "seed": args.seed,
        "sha256": sha256,
        "queries": queries,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(fixture, indent=2, ensure_ascii=False) + "\n")

    print(f"\nWrote {len(queries)} blind holdout queries to {args.out} (sha256={sha256[:16]})")
    print("By category:")
    for k, v in sorted(by_cat.items()):
        print(f"  {k:<22} {v}")
    print("By independent source:")
    for k, v in sorted(by_src.items()):
        print(f"  {k:<28} {v}")


if __name__ == "__main__":
    main()
