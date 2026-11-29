#!/usr/bin/env python3
"""
Deterministic benchmark generator for texspace3 (California + Hawaii).

Samples ground-truth queries directly from the partitioned SQLite shards
(`data/index/shards/{ca,hi}/{core.db,parcels.db}`) across 10 evaluation slices:
  1. parcel_exact         (60 CA/SF parcels with exact polygon centroids)
  2. parcel_apn           (30 direct APN/TMK lookups: 20 SF + 10 Honolulu)
  3. clean_address        (80 clean street addresses: 55 CA + 25 HI)
  4. light_typo           (70 single-typo / dropped-comma addresses: 50 CA + 20 HI)
  5. moderate_mutation    (70 reordered / multi-typo / noisy addresses: 50 CA + 20 HI)
  6. conflicting_city     (50 addresses with wrong neighboring or cross-shard city)
  7. interpolation        (40 missing mid-block numbers verifying Tier-3 interpolation)
  8. cross_street         (40 verified intersecting street pairs, clean + noisy)
  9. diacritics           (30 Hawaiian okina/kahako + ASCII-folded queries)
 10. landmarks_disambig   (30 famous CA+HI landmarks, highways & disambiguation pairs)

Output format matches `texspace eval` (`eval/ca_hi_benchmark.json`).
"""

from __future__ import annotations

import argparse
import json
import math
import random
import re
import sqlite3
import struct
import unicodedata
from collections import defaultdict
from pathlib import Path
from typing import Any


SEED = 20261128

# Major cities with verified centers & safe inner sampling radii (km) and wrong neighbor cities.
CA_CITIES = [
    ("San Francisco", "CA", 37.7749, -122.4194, 6.0, "Oakland"),
    ("Los Angeles", "CA", 34.0522, -118.2437, 10.0, "Santa Monica"),
    ("San Diego", "CA", 32.7157, -117.1611, 8.0, "Chula Vista"),
    ("San Jose", "CA", 37.3382, -121.8863, 7.0, "Santa Clara"),
    ("Sacramento", "CA", 38.5816, -121.4944, 6.0, "Davis"),
    ("Palo Alto", "CA", 37.4419, -122.1430, 3.5, "Menlo Park"),
    ("Oakland", "CA", 37.8044, -122.2712, 4.5, "Berkeley"),
    ("Berkeley", "CA", 37.8715, -122.2730, 2.5, "Oakland"),
    ("Fresno", "CA", 36.7378, -119.7871, 6.0, "Clovis"),
    ("Santa Barbara", "CA", 34.4208, -119.6982, 4.0, "Goleta"),
]

HI_CITIES = [
    ("Honolulu", "HI", 21.3069, -157.8583, 7.0, "Kailua"),
    ("Kailua", "HI", 21.4022, -157.7394, 3.5, "Kaneohe"),
    ("Kaneohe", "HI", 21.4180, -157.8036, 3.5, "Kailua"),
    ("Hilo", "HI", 19.7241, -155.0868, 4.5, "Kailua-Kona"),
    ("Kahului", "HI", 20.8893, -156.4729, 3.5, "Wailuku"),
]

SUFFIX_SWAPS = [
    ("Street", "St"),
    ("Avenue", "Ave"),
    ("Boulevard", "Blvd"),
    ("Drive", "Dr"),
    ("Road", "Rd"),
    ("Lane", "Ln"),
    ("Court", "Ct"),
    ("Place", "Pl"),
    ("Way", "Way"),
]

DIRECTIONALS = {"North", "South", "East", "West", "N", "S", "E", "W"}


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def ascii_fold(s: str) -> str:
    s = s.replace("ʻ", "").replace("‘", "").replace("’", "").replace("`", "").replace("'", "")
    nfkd = unicodedata.normalize("NFKD", s)
    return "".join(c for c in nfkd if not unicodedata.combining(c))


def has_hawaiian_diacritics(s: str) -> bool:
    return any(ch in s for ch in "āēīōūĀĒĪŌŪʻ")


def is_clean_street_name(name: str) -> bool:
    if not name or len(name) < 5 or len(name) > 48:
        return False
    if any(ch in name for ch in "();:/@#&"):
        return False
    # Require at least one alphabetic word of len >= 3 (avoid bare numbers/refs).
    words = [w for w in re.split(r"\s+", name.strip()) if w.isalpha()]
    return any(len(w) >= 3 for w in words)


def swap_suffix(street: str, rng: random.Random) -> str:
    parts = street.split()
    if len(parts) < 2:
        return street
    last = parts[-1]
    for full, abbr in SUFFIX_SWAPS:
        if last.lower() == full.lower():
            return " ".join(parts[:-1] + [abbr if rng.random() < 0.7 else full])
        if last.lower() == abbr.lower():
            return " ".join(parts[:-1] + [full if rng.random() < 0.5 else abbr])
    return street


def drop_directional(street: str) -> str:
    parts = street.split()
    if len(parts) >= 3 and parts[0] in DIRECTIONALS:
        return " ".join(parts[1:])
    return street


def inject_typo(word: str, rng: random.Random) -> str:
    """Apply a realistic single-character typo (delete, transpose, duplicate, substitute)
    to an alphabetic word of length >= 5, avoiding position 0 so trigrams remain recoverable."""
    if len(word) < 5 or not word.isalpha():
        return word
    # Prefer interior index 1..len-2
    idx = rng.randint(1, len(word) - 2)
    op = rng.choice(["delete", "transpose", "duplicate", "sub"])
    if op == "delete":
        return word[:idx] + word[idx + 1 :]
    if op == "transpose" and idx + 1 < len(word) and word[idx] != word[idx + 1]:
        return word[:idx] + word[idx + 1] + word[idx] + word[idx + 2 :]
    if op == "duplicate":
        return word[: idx + 1] + word[idx] + word[idx + 1 :]
    # Keyboard/vowel substitution
    subs = {"a": "e", "e": "a", "i": "e", "o": "u", "s": "z", "c": "s", "t": "d", "n": "m", "r": "t"}
    ch = word[idx].lower()
    rep = subs.get(ch, "e" if ch != "e" else "a")
    if word[idx].isupper():
        rep = rep.upper()
    return word[:idx] + rep + word[idx + 1 :]


def mutate_street(street: str, rng: random.Random) -> str:
    parts = street.split()
    # Pick the longest non-suffix alphabetic word of length >= 5
    suffixes = {s.lower() for pair in SUFFIX_SWAPS for s in pair}
    candidates = [
        i for i, w in enumerate(parts)
        if w.isalpha() and len(w) >= 5 and w.lower() not in suffixes and w not in DIRECTIONALS
    ]
    if not candidates:
        candidates = [i for i, w in enumerate(parts) if w.isalpha() and len(w) >= 5]
    if not candidates:
        return street
    pick = max(candidates, key=lambda i: len(parts[i]))
    parts[pick] = inject_typo(parts[pick], rng)
    return " ".join(parts)


def mutate_city(city: str, rng: random.Random) -> str:
    parts = city.split()
    candidates = [i for i, w in enumerate(parts) if w.isalpha() and len(w) >= 5]
    if not candidates:
        return city
    pick = max(candidates, key=lambda i: len(parts[i]))
    parts[pick] = inject_typo(parts[pick], rng)
    return " ".join(parts)


def build_zip_to_city_map(conn: sqlite3.Connection) -> dict[str, str]:
    """Map 5-digit WOF postalcode -> WOF parent locality name via entities.parents + wof_labels."""
    wof_labels: dict[int, tuple[str, int]] = {}
    for wid, name, layer in conn.execute("SELECT wof_id, name, layer FROM wof_labels"):
        wof_labels[wid] = (name, layer)

    zip_city: dict[str, str] = {}
    for name, parents_blob in conn.execute(
        "SELECT name, parents FROM entities WHERE layer = 7"
    ):
        z = name.strip()
        if len(z) != 5 or not z.isdigit():
            continue
        if not parents_blob or len(parents_blob) % 8 != 0:
            continue
        n = len(parents_blob) // 8
        pids = struct.unpack(f"<{n}q", parents_blob)
        for pid in pids:
            lbl = wof_labels.get(pid)
            if lbl and lbl[1] == 3:  # Layer::Locality
                zip_city[z] = lbl[0]
                break
    return zip_city


def parse_wkb_linestrings(blob: bytes) -> list[list[tuple[float, float]]]:
    """Minimal little-endian WKB parser for LineString (2) and MultiLineString (5).
    Returns list of polylines as [(lat, lon), ...]."""
    if not blob or len(blob) < 9:
        return []
    pos = 0

    def read_line(offset: int) -> tuple[list[tuple[float, float]], int]:
        if offset + 9 > len(blob):
            return [], len(blob)
        endian = blob[offset]
        fmt = "<" if endian == 1 else ">"
        gtype, npts = struct.unpack_from(f"{fmt}II", blob, offset + 1)
        offset += 9
        if gtype != 2 or offset + npts * 16 > len(blob):
            return [], len(blob)
        pts = []
        for _ in range(npts):
            x, y = struct.unpack_from(f"{fmt}dd", blob, offset)
            offset += 16
            pts.append((y, x))  # (lat, lon)
        return pts, offset

    endian = blob[0]
    fmt = "<" if endian == 1 else ">"
    gtype = struct.unpack_from(f"{fmt}I", blob, 1)[0]
    if gtype == 2:
        pts, _ = read_line(0)
        return [pts] if pts else []
    if gtype == 5:
        nlines = struct.unpack_from(f"{fmt}I", blob, 5)[0]
        pos = 9
        lines = []
        for _ in range(nlines):
            pts, pos = read_line(pos)
            if pts:
                lines.append(pts)
        return lines
    return []


def sample_parcel_exact(
    ca_core: sqlite3.Connection,
    ca_parcels: sqlite3.Connection,
    rng: random.Random,
    count: int = 60,
) -> list[dict[str, Any]]:
    streets = {
        eid: name
        for eid, name in ca_core.execute("SELECT entity_id, name FROM entities WHERE layer = 9")
    }
    rows = ca_parcels.execute(
        """
        SELECT parcel_id, apn_display, street_entity_id, from_number, to_number,
               from_num_int, to_num_int, lat, lon, postcode
        FROM parcels
        WHERE street_entity_id IS NOT NULL
          AND from_num_int IS NOT NULL
          AND from_num_int > 0
          AND from_num_int = to_num_int
        """
    ).fetchall()

    # Keep only parcels whose (street_entity_id, from_number) is unique to avoid ambiguous condos
    freq: dict[tuple[int, str], int] = defaultdict(int)
    for r in rows:
        freq[(r[2], r[3])] += 1

    candidates = []
    for r in rows:
        pid, apn, sid, fnum, _tnum, fint, _tint, lat, lon, pc = r
        if freq[(sid, fnum)] != 1:
            continue
        sname = streets.get(sid, "")
        if not is_clean_street_name(sname):
            continue
        if not (37.705 <= lat <= 37.812 and -122.515 <= lon <= -122.355):
            continue
        candidates.append((pid, apn, sid, fnum, sname, lat, lon, pc))

    rng.shuffle(candidates)
    picked = []
    used_streets: dict[str, int] = defaultdict(int)
    for pid, apn, sid, fnum, sname, lat, lon, pc in candidates:
        if used_streets[sname] >= 2:
            continue
        used_streets[sname] += 1
        st_disp = swap_suffix(sname, rng)
        if pc and len(pc) == 5 and pc.isdigit() and len(picked) % 2 == 0:
            q = f"{fnum} {st_disp}, San Francisco, CA {pc}"
        else:
            q = f"{fnum} {st_disp}, San Francisco, CA"
        picked.append(
            {
                "id": f"parcel_exact_{len(picked)+1:03d}",
                "category": "parcel_exact",
                "region": "CA",
                "query": q,
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 100.0,
                "expected_match_type": "parcel",
            }
        )
        if len(picked) >= count:
            break
    return picked


def sample_parcel_apn(
    ca_parcels: sqlite3.Connection,
    hi_parcels: sqlite3.Connection,
    rng: random.Random,
    ca_count: int = 20,
    hi_count: int = 10,
) -> list[dict[str, Any]]:
    out = []

    # Unique APNs in CA SF
    ca_rows = ca_parcels.execute(
        """
        SELECT apn_norm, apn_display, lat, lon, COUNT(*) AS cnt
        FROM parcels
        GROUP BY apn_norm
        HAVING cnt = 1 AND length(apn_norm) >= 7
        """
    ).fetchall()
    rng.shuffle(ca_rows)
    for idx, (_norm, disp, lat, lon, _cnt) in enumerate(ca_rows[:ca_count]):
        q = f"APN {disp}" if idx % 2 == 0 else disp
        out.append(
            {
                "id": f"parcel_apn_ca_{idx+1:03d}",
                "category": "parcel_apn",
                "region": "CA",
                "query": q,
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 50.0,
                "expected_match_type": "parcel_apn",
            }
        )

    hi_rows = hi_parcels.execute(
        """
        SELECT apn_norm, apn_display, lat, lon, COUNT(*) AS cnt
        FROM parcels
        GROUP BY apn_norm
        HAVING cnt = 1 AND length(apn_norm) >= 8
        """
    ).fetchall()
    rng.shuffle(hi_rows)
    for idx, (_norm, disp, lat, lon, _cnt) in enumerate(hi_rows[:hi_count]):
        q = f"TMK {disp}" if idx % 2 == 0 else disp
        out.append(
            {
                "id": f"parcel_apn_hi_{idx+1:03d}",
                "category": "parcel_apn",
                "region": "HI",
                "query": q,
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 50.0,
                "expected_match_type": "parcel_apn",
            }
        )
    return out


def collect_verified_addresses(
    conn: sqlite3.Connection,
    cities: list[tuple[str, str, float, float, float, str]],
    rng: random.Random,
    per_city_cap: int,
) -> list[dict[str, Any]]:
    """Collect ground-truth (housenumber, street, city, state, zip, lat, lon, wrong_city)
    verified by BOTH city proximity and WOF postalcode parent locality."""
    zip_to_city = build_zip_to_city_map(conn)
    streets = {
        eid: name
        for eid, name in conn.execute("SELECT entity_id, name FROM entities WHERE layer = 9")
    }

    # Build normalized city lookup (case-insensitive)
    city_info = {c[0].lower(): c for c in cities}
    # Which ZIPs unambiguously belong to one of our target cities?
    valid_zips: dict[str, tuple[str, str, float, float, float, str]] = {}
    for z, cname in zip_to_city.items():
        key = ascii_fold(cname).lower()
        if key in city_info:
            valid_zips[z] = city_info[key]

    by_city: dict[str, list[dict[str, Any]]] = defaultdict(list)

    # Pull addresses with non-empty 5-digit postcodes belonging to our target cities.
    cur = conn.execute(
        """
        SELECT street_entity_id, housenumber, lat, lon, postcode
        FROM addresses
        WHERE length(postcode) = 5
        """
    )
    for sid, hnum, lat, lon, pc in cur:
        info = valid_zips.get(pc)
        if not info:
            continue
        if not hnum.isdigit():
            continue
        sname = streets.get(sid, "")
        if not is_clean_street_name(sname):
            continue
        cname, state, clat, clon, rad_km, wrong_city = info
        if haversine_m(lat, lon, clat, clon) > rad_km * 1000.0:
            continue
        by_city[cname].append(
            {
                "street_entity_id": sid,
                "housenumber": hnum,
                "street": sname,
                "city": cname,
                "state": state,
                "postcode": pc,
                "lat": lat,
                "lon": lon,
                "wrong_city": wrong_city,
            }
        )

    # Diversify streets per city
    pool: list[dict[str, Any]] = []
    for cname, state, *_ in cities:
        items = by_city.get(cname, [])
        rng.shuffle(items)
        street_counts: dict[str, int] = defaultdict(int)
        kept = []
        for it in items:
            if street_counts[it["street"]] >= 3:
                continue
            street_counts[it["street"]] += 1
            kept.append(it)
            if len(kept) >= per_city_cap:
                break
        pool.extend(kept)
    rng.shuffle(pool)
    return pool


def build_address_slices(
    ca_pool: list[dict[str, Any]],
    hi_pool: list[dict[str, Any]],
    rng: random.Random,
) -> list[dict[str, Any]]:
    """Disjointly partition CA + HI verified addresses into:
    clean_address (55 CA + 25 HI), light_typo (50 CA + 20 HI),
    moderate_mutation (50 CA + 20 HI), conflicting_city (35 CA + 15 HI)."""
    out: list[dict[str, Any]] = []
    ca_i, hi_i = 0, 0

    def take(region: str, n: int) -> list[dict[str, Any]]:
        nonlocal ca_i, hi_i
        if region == "CA":
            sl = ca_pool[ca_i : ca_i + n]
            ca_i += len(sl)
            return sl
        sl = hi_pool[hi_i : hi_i + n]
        hi_i += len(sl)
        return sl

    # 1. clean_address
    clean_items = take("CA", 55) + take("HI", 25)
    for idx, it in enumerate(clean_items):
        st = swap_suffix(it["street"], rng)
        if idx % 3 == 0:
            q = f"{it['housenumber']} {st}, {it['city']}, {it['state']} {it['postcode']}"
        elif idx % 3 == 1:
            q = f"{it['housenumber']} {st}, {it['city']}, {it['state']}"
        else:
            q = f"{it['housenumber']} {st}, {it['city']} {it['postcode']}"
        out.append(
            {
                "id": f"clean_addr_{idx+1:03d}",
                "category": "clean_address",
                "region": it["state"],
                "query": q,
                "expected_lat": round(it["lat"], 6),
                "expected_lon": round(it["lon"], 6),
                "max_error_m": 250.0,
            }
        )

    # 2. light_typo
    light_items = take("CA", 50) + take("HI", 20)
    for idx, it in enumerate(light_items):
        st = swap_suffix(it["street"], rng)
        if idx % 2 == 0:
            st = mutate_street(st, rng)
            city = it["city"]
        else:
            city = mutate_city(it["city"], rng)
        q = f"{it['housenumber']} {st} {city} {it['state']} {it['postcode']}"
        out.append(
            {
                "id": f"light_typo_{idx+1:03d}",
                "category": "light_typo",
                "region": it["state"],
                "query": q,
                "expected_lat": round(it["lat"], 6),
                "expected_lon": round(it["lon"], 6),
                "max_error_m": 250.0,
            }
        )

    # 3. moderate_mutation (reordered tokens + typo + filler noise / dropped directional)
    mod_items = take("CA", 50) + take("HI", 20)
    for idx, it in enumerate(mod_items):
        st = mutate_street(swap_suffix(drop_directional(it["street"]), rng), rng)
        city = mutate_city(it["city"], rng) if idx % 2 == 0 else it["city"]
        pattern = idx % 4
        if pattern == 0:
            q = f"{it['postcode']} {city} {it['housenumber']} {st}"
        elif pattern == 1:
            q = f"near {it['housenumber']} {st} in {city} {it['postcode']}"
        elif pattern == 2:
            q = f"{st} {it['housenumber']} {city} {it['state']} {it['postcode']}"
        else:
            q = f"{city} {it['state']} {it['postcode']} {it['housenumber']} {st}"
        out.append(
            {
                "id": f"moderate_mut_{idx+1:03d}",
                "category": "moderate_mutation",
                "region": it["state"],
                "query": q,
                "expected_lat": round(it["lat"], 6),
                "expected_lon": round(it["lon"], 6),
                "max_error_m": 250.0,
            }
        )

    # 4. conflicting_city (neighboring wrong city + cross-shard wrong city!)
    conf_items = take("CA", 35) + take("HI", 15)
    for idx, it in enumerate(conf_items):
        st = swap_suffix(it["street"], rng)
        if idx % 5 < 2:
            # Cross-shard conflicting city!
            wrong = "Honolulu" if it["state"] == "CA" else "Oakland"
        else:
            wrong = it["wrong_city"]
        q = f"{it['housenumber']} {st} {it['postcode']} {wrong}"
        out.append(
            {
                "id": f"conflict_city_{idx+1:03d}",
                "category": "conflicting_city",
                "region": it["state"],
                "query": q,
                "expected_lat": round(it["lat"], 6),
                "expected_lon": round(it["lon"], 6),
                "max_error_m": 250.0,
            }
        )

    return out


def sample_interpolation(
    conn: sqlite3.Connection,
    region: str,
    cities: list[tuple[str, str, float, float, float, str]],
    rng: random.Random,
    count: int,
    exclude_sf: bool = False,
) -> list[dict[str, Any]]:
    """Find true mid-block missing house numbers between two real same-parity address points
    on the same street entity, verifying that the missing number does NOT exist in addresses."""
    zip_to_city = build_zip_to_city_map(conn)
    streets = {
        eid: name
        for eid, name in conn.execute("SELECT entity_id, name FROM entities WHERE layer = 9")
    }
    city_names = {c[0].lower(): c[0] for c in cities}

    by_street: dict[int, list[tuple[int, float, float, str]]] = defaultdict(list)
    for sid, hnum, lat, lon, pc in conn.execute(
        "SELECT street_entity_id, housenumber, lat, lon, postcode FROM addresses WHERE length(postcode) = 5"
    ):
        if not hnum.isdigit():
            continue
        if exclude_sf and (37.70 <= lat <= 37.82 and -122.52 <= lon <= -122.35):
            continue
        cname = zip_to_city.get(pc)
        if not cname or ascii_fold(cname).lower() not in city_names:
            continue
        by_street[sid].append((int(hnum), lat, lon, pc))

    sids = [sid for sid, pts in by_street.items() if len(pts) >= 6]
    rng.shuffle(sids)

    picked = []
    used_names: set[str] = set()
    for sid in sids:
        sname = streets.get(sid, "")
        if not is_clean_street_name(sname) or sname in used_names:
            continue
        pts = sorted(by_street[sid], key=lambda x: x[0])
        existing = {p[0] for p in pts}

        # Find a clean same-parity gap [n1, n2] with 4 <= n2 - n1 <= 24 and 15m <= dist <= 160m
        found = None
        for i in range(len(pts) - 1):
            n1, la1, lo1, pc1 = pts[i]
            # Look forward for next point with same parity & same postcode
            for j in range(i + 1, min(i + 5, len(pts))):
                n2, la2, lo2, pc2 = pts[j]
                if pc1 != pc2 or (n1 % 2) != (n2 % 2):
                    continue
                gap = n2 - n1
                if gap < 4 or gap > 24:
                    continue
                dist = haversine_m(la1, lo1, la2, lo2)
                if not (15.0 <= dist <= 160.0):
                    continue
                mid = n1 + (gap // 2)
                # Keep same parity
                if mid % 2 != n1 % 2:
                    mid += 1
                if mid <= n1 or mid >= n2 or mid in existing:
                    continue
                t = (mid - n1) / float(n2 - n1)
                ela = la1 + t * (la2 - la1)
                elo = lo1 + t * (lo2 - lo1)
                found = (mid, ela, elo, pc1)
                break
            if found:
                break

        if not found:
            continue
        mid, ela, elo, pc = found
        cname = city_names[ascii_fold(zip_to_city[pc]).lower()]
        used_names.add(sname)
        st = swap_suffix(sname, rng)
        q = f"{mid} {st}, {cname}, {region} {pc}"
        picked.append(
            {
                "id": f"interp_{region.lower()}_{len(picked)+1:03d}",
                "category": "interpolation",
                "region": region,
                "query": q,
                "expected_lat": round(ela, 6),
                "expected_lon": round(elo, 6),
                "max_error_m": 250.0,
                "expected_match_type": "interpolated",
            }
        )
        if len(picked) >= count:
            break
    return picked


def sample_cross_streets(
    conn: sqlite3.Connection,
    region: str,
    cities: list[tuple[str, str, float, float, float, str]],
    rng: random.Random,
    count: int,
) -> list[dict[str, Any]]:
    """Find true intersecting street pairs inside target cities by spatial grid hashing
    of decoded WKB LineString vertices."""
    picked: list[dict[str, Any]] = []
    per_city = max(2, math.ceil(count / len(cities)) + 1)

    for cname, state, clat, clon, rad_km, _wrong in cities:
        if len(picked) >= count:
            break
        # ~0.045 deg window around city center
        dlat = min(rad_km, 4.5) / 111.0
        dlon = min(rad_km, 4.5) / (111.0 * math.cos(math.radians(clat)))
        rows = conn.execute(
            """
            SELECT entity_id, name, geom_wkb
            FROM entities
            WHERE layer = 9
              AND lat BETWEEN ? AND ?
              AND lon BETWEEN ? AND ?
            """,
            (clat - dlat, clat + dlat, clon - dlon, clon + dlon),
        ).fetchall()

        # Hash vertices onto ~11m grid cells (~1e-4 deg) to find exact intersections
        grid: dict[tuple[int, int], list[tuple[int, str, float, float]]] = defaultdict(list)
        for eid, name, wkb in rows:
            if not is_clean_street_name(name):
                continue
            for line in parse_wkb_linestrings(wkb):
                for la, lo in line:
                    key = (int(round(la * 10_000)), int(round(lo * 10_000)))
                    grid[key].append((eid, name, la, lo))

        pairs = []
        seen_pair_names: set[tuple[str, str]] = set()
        for pts in grid.values():
            if len(pts) < 2 or len(pts) > 8:
                continue
            for i in range(len(pts)):
                for j in range(i + 1, len(pts)):
                    e1, n1, la1, lo1 = pts[i]
                    e2, n2, la2, lo2 = pts[j]
                    if e1 == e2 or n1.lower() == n2.lower():
                        continue
                    # Avoid same base street with different directionals (e.g. N Main & S Main)
                    if drop_directional(n1).lower() == drop_directional(n2).lower():
                        continue
                    if haversine_m(la1, lo1, la2, lo2) > 12.0:
                        continue
                    k = tuple(sorted((n1.lower(), n2.lower())))
                    if k in seen_pair_names:
                        continue
                    seen_pair_names.add(k)
                    pairs.append((n1, n2, (la1 + la2) / 2.0, (lo1 + lo2) / 2.0))

        rng.shuffle(pairs)
        city_added = 0
        used_streets: set[str] = set()
        for n1, n2, ix_la, ix_lo in pairs:
            if n1 in used_streets or n2 in used_streets:
                continue
            used_streets.add(n1)
            used_streets.add(n2)
            s1 = swap_suffix(n1, rng)
            s2 = swap_suffix(n2, rng)
            noisy = (len(picked) % 2 == 1)
            if noisy:
                s1 = mutate_street(drop_directional(s1), rng)
                s2 = drop_directional(s2)
                q = f"near {s1} and {s2} {cname} {state}"
            else:
                sep = " & " if (len(picked) % 4 == 0) else " and "
                q = f"{s1}{sep}{s2}, {cname}, {state}"
            picked.append(
                {
                    "id": f"cross_{region.lower()}_{len(picked)+1:03d}",
                    "category": "cross_street",
                    "region": region,
                    "query": q,
                    "expected_lat": round(ix_la, 6),
                    "expected_lon": round(ix_lo, 6),
                    "max_error_m": 250.0,
                    "expected_match_type": "intersection",
                }
            )
            city_added += 1
            if city_added >= per_city or len(picked) >= count:
                break
    return picked


def sample_hawaiian_diacritics(
    hi_core: sqlite3.Connection,
    rng: random.Random,
    count: int = 30,
) -> list[dict[str, Any]]:
    """Sample real Hawaiian streets, localities, and landmarks with okina/kahako
    and generate both diacritic and ASCII-folded queries."""
    out: list[dict[str, Any]] = []

    # 1. Honolulu streets with Hawaiian diacritics & real addresses
    rows = hi_core.execute(
        """
        SELECT e.entity_id, e.name, a.housenumber, a.lat, a.lon, a.postcode
        FROM entities e
        JOIN addresses a ON a.street_entity_id = e.entity_id
        WHERE e.layer = 9
          AND a.lat BETWEEN 21.25 AND 21.38
          AND a.lon BETWEEN -157.93 AND -157.76
        """
    ).fetchall()
    diacritic_addrs = [r for r in rows if has_hawaiian_diacritics(r[1]) and r[2].isdigit()]
    rng.shuffle(diacritic_addrs)
    used_st: set[str] = set()
    for _eid, sname, hnum, lat, lon, pc in diacritic_addrs:
        if sname in used_st:
            continue
        used_st.add(sname)
        # Emit diacritic version on even, ASCII-folded on odd
        use_diacritic = (len(out) % 2 == 0)
        disp_st = sname if use_diacritic else ascii_fold(sname)
        state_str = "Hawaiʻi" if use_diacritic else "HI"
        q = f"{hnum} {disp_st}, Honolulu, {state_str}" + (f" {pc}" if pc else "")
        out.append(
            {
                "id": f"hi_diacritic_{len(out)+1:03d}",
                "category": "diacritics",
                "region": "HI",
                "query": q,
                "expected_lat": round(lat, 6),
                "expected_lon": round(lon, 6),
                "max_error_m": 250.0,
            }
        )
        if len(out) >= 16:
            break

    # 2. Well-known Hawaiian places/landmarks with diacritics (both diacritic & ASCII variants)
    place_candidates = [
        ("Kāneʻohe", "Kāneʻohe, Hawaiʻi", 3, 2500.0),
        ("Kāneʻohe", "Kaneohe Hawaii", 3, 2500.0),
        ("Waikīkī", "Waikīkī, Honolulu, Hawaiʻi", 5, 2500.0),
        ("Waikīkī", "Waikiki Honolulu HI", 5, 2500.0),
        ("Lāhainā", "Lāhainā, Hawaiʻi", 3, 2500.0),
        ("Lāhainā", "Lahaina HI", 3, 2500.0),
        ("Kīhei", "Kīhei, Hawaiʻi", 3, 2500.0),
        ("Kīhei", "Kihei Hawaii", 3, 2500.0),
        ("Hāna", "Hāna, Maui, Hawaiʻi", 3, 3000.0),
        ("Haleakalā", "Haleakalā Hawaii", 10, 5000.0),
        ("Mānoa", "Mānoa, Honolulu, HI", 5, 2500.0),
        ("Mānoa", "Manoa Honolulu HI", 5, 2500.0),
        ("Kāhala", "Kāhala, Honolulu, HI", 5, 2500.0),
        ("Pāʻia", "Pāʻia, Hawaiʻi", 3, 2500.0),
    ]
    for target_name, q, pref_layer, max_err in place_candidates:
        if len(out) >= count:
            break
        row = hi_core.execute(
            """
            SELECT lat, lon FROM entities
            WHERE (lower(name) = lower(?) OR lower(name) = lower(?))
              AND layer IN (?, 3, 5, 10)
            ORDER BY CASE WHEN layer = ? THEN 0 ELSE 1 END, popularity DESC
            LIMIT 1
            """,
            (target_name, ascii_fold(target_name), pref_layer, pref_layer),
        ).fetchone()
        if not row:
            continue
        out.append(
            {
                "id": f"hi_diacritic_{len(out)+1:03d}",
                "category": "diacritics",
                "region": "HI",
                "query": q,
                "expected_lat": round(row[0], 6),
                "expected_lon": round(row[1], 6),
                "max_error_m": max_err,
            }
        )
    return out


def sample_landmarks_and_disambig(
    ca_core: sqlite3.Connection,
    hi_core: sqlite3.Connection,
) -> list[dict[str, Any]]:
    """Curated set of famous CA & HI landmarks, disambiguation pairs, and highway refs
    grounded against verified coordinates in the shards."""
    specs = [
        # (id, region, query, sql_name_like, layer_list, near_lat, near_lon, max_err_m)
        ("ld_balboa_sd", "CA", "Balboa Park San Diego", "Balboa Park", (10, 11, 5), 32.731, -117.150, 1500.0),
        ("ld_balboa_sf", "CA", "Balboa Park SF", "Balboa Park", (10, 11, 5), 37.724, -122.444, 1000.0),
        ("ld_mission_sf", "CA", "Mission District San Francisco", "Mission District", (5, 4), 37.760, -122.419, 1500.0),
        ("ld_ggb_typo", "CA", "Golden Gate Brige SF", "Golden Gate Bridge", (10, 9), 37.819, -122.478, 1500.0),
        ("ld_stanford", "CA", "Stanford University Palo Alto CA", "Stanford University", (8, 10, 11), 37.427, -122.170, 2000.0),
        ("ld_el_camino_pa", "CA", "El Camino Real Palo Alto", "El Camino Real", (9,), 37.435, -122.155, 5000.0),
        ("ld_hollywood_highland", "CA", "Hollywood Blvd and Highland Ave Los Angeles", None, (9,), 34.1016, -118.3387, 300.0),
        ("ld_beverly_90210", "CA", "Beverly Hills 90210 CA", "90210", (7,), 34.103, -118.410, 2000.0),
        ("ld_alcatraz", "CA", "Alcatraz Island San Francisco", "Alcatraz Island", (10, 11), 37.827, -122.423, 1000.0),
        ("ld_griffith_obs", "CA", "Griffith Observatory Los Angeles", "Griffith Observatory", (10, 11), 34.118, -118.300, 1000.0),
        ("ld_yosemite", "CA", "Yosemite Valley California", "Yosemite Valley", (10, 3), 37.745, -119.593, 4000.0),
        ("ld_lake_tahoe", "CA", "Lake Tahoe California", "Lake Tahoe", (10,), 39.096, -120.032, 10000.0),
        ("ld_sfo", "CA", "San Francisco International Airport", "San Francisco International Airport", (10, 11, 8), 37.619, -122.375, 2500.0),
        ("ld_lax", "CA", "Los Angeles International Airport", "Los Angeles International Airport", (10, 11, 8), 33.942, -118.408, 2500.0),
        ("ld_disneyland", "CA", "Disneyland Anaheim CA", "Disneyland", (10, 11, 8), 33.812, -117.919, 1500.0),
        ("ld_santa_monica_pier", "CA", "Santa Monica Pier California", "Santa Monica Pier", (10, 11), 34.009, -118.497, 1000.0),
        ("ld_uc_berkeley", "CA", "University of California Berkeley", "University of California, Berkeley", (8, 10, 11), 37.872, -122.259, 2000.0),
        ("ld_fishermans_wharf", "CA", "Fishermans Wharf San Francisco", "Fisherman's Wharf", (5, 10, 11), 37.808, -122.417, 1500.0),
        ("ld_venice_beach", "CA", "Venice Beach Los Angeles", "Venice Beach", (5, 10, 11), 33.985, -118.470, 2000.0),
        ("ld_pasadena_typo", "CA", "Pasdena California", "Pasadena", (3,), 34.148, -118.144, 5000.0),
        # Hawaii
        ("ld_hi_kailua_oahu", "HI", "Kailua Honolulu HI", "Kailua", (3,), 21.402, -157.739, 3000.0),
        ("ld_hi_kailua_kona", "HI", "Kailua-Kona Hawaii", "Kailua-Kona", (3,), 19.640, -155.997, 7000.0),
        ("ld_hi_pearl_harbor_typo", "HI", "Perl Harbor Honolul HI", "Pearl Harbor", (10, 11, 5), 21.365, -157.950, 3000.0),
        ("ld_hi_h1", "HI", "H-1 in Honolulu", "Queen Liliʻuokalani Freeway", (9,), 21.309, -157.850, 10000.0),
        ("ld_hi_diamond_head", "HI", "Diamond Head Honolulu HI", "Diamond Head", (10, 5), 21.262, -157.806, 2500.0),
        ("ld_hi_hanauma", "HI", "Hanauma Bay Honolulu", "Hanauma Bay", (10, 11), 21.269, -157.694, 1500.0),
        ("ld_hi_iolani", "HI", "Iolani Palace Honolulu", "ʻIolani Palace", (10, 11), 21.307, -157.859, 1000.0),
        ("ld_hi_hnl", "HI", "Daniel K Inouye International Airport Honolulu", "Daniel K. Inouye International Airport", (10, 11, 8), 21.324, -157.925, 2500.0),
        ("ld_hi_waimea_kauai", "HI", "Waimea Kauai HI", "Waimea", (3,), 21.958, -159.671, 3000.0),
        ("ld_hi_hilo", "HI", "Hilo Hawaii", "Hilo", (3,), 19.724, -155.087, 4000.0),
    ]

    out = []
    for qid, region, q, name_hint, _layers, nla, nlo, max_err in specs:
        conn = ca_core if region == "CA" else hi_core
        ela, elo = nla, nlo
        if name_hint:
            rows = conn.execute(
                "SELECT lat, lon FROM entities WHERE lower(name) = lower(?)",
                (name_hint,),
            ).fetchall()
            best_d = 5000.0
            for rla, rlo in rows:
                d = haversine_m(nla, nlo, rla, rlo)
                if d < best_d:
                    best_d = d
                    ela, elo = rla, rlo
        out.append(
            {
                "id": qid,
                "category": "landmarks_disambig",
                "region": region,
                "query": q,
                "expected_lat": round(ela, 6),
                "expected_lon": round(elo, 6),
                "max_error_m": max_err,
            }
        )
    return out


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate seeded CA+HI benchmark fixture")
    parser.add_argument("--index-dir", type=Path, default=Path("data/index"))
    parser.add_argument("--out", type=Path, default=Path("eval/ca_hi_benchmark.json"))
    parser.add_argument("--seed", type=int, default=SEED)
    args = parser.parse_args()

    rng = random.Random(args.seed)

    ca_core = sqlite3.connect(f"file:{args.index_dir}/shards/ca/core.db?mode=ro", uri=True)
    ca_parcels = sqlite3.connect(f"file:{args.index_dir}/shards/ca/parcels.db?mode=ro", uri=True)
    hi_core = sqlite3.connect(f"file:{args.index_dir}/shards/hi/core.db?mode=ro", uri=True)
    hi_parcels = sqlite3.connect(f"file:{args.index_dir}/shards/hi/parcels.db?mode=ro", uri=True)

    queries: list[dict[str, Any]] = []
    queries.extend(sample_parcel_exact(ca_core, ca_parcels, rng, count=60))
    queries.extend(sample_parcel_apn(ca_parcels, hi_parcels, rng, ca_count=20, hi_count=10))

    ca_pool = collect_verified_addresses(ca_core, CA_CITIES, rng, per_city_cap=30)
    hi_pool = collect_verified_addresses(hi_core, HI_CITIES, rng, per_city_cap=30)
    queries.extend(build_address_slices(ca_pool, hi_pool, rng))

    queries.extend(sample_interpolation(ca_core, "CA", CA_CITIES, rng, count=30, exclude_sf=True))
    queries.extend(sample_interpolation(hi_core, "HI", HI_CITIES, rng, count=10, exclude_sf=False))
    queries.extend(sample_cross_streets(ca_core, "CA", CA_CITIES, rng, count=30))
    queries.extend(sample_cross_streets(hi_core, "HI", HI_CITIES, rng, count=10))
    queries.extend(sample_hawaiian_diacritics(hi_core, rng, count=30))
    queries.extend(sample_landmarks_and_disambig(ca_core, hi_core))

    by_cat: dict[str, int] = defaultdict(int)
    by_reg: dict[str, int] = defaultdict(int)
    for q in queries:
        by_cat[q["category"]] += 1
        by_reg[q["region"]] += 1

    fixture = {
        "description": f"Seeded California + Hawaii regression & competitor benchmark (seed={args.seed}, {len(queries)} queries)",
        "seed": args.seed,
        "queries": queries,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(fixture, indent=2, ensure_ascii=False) + "\n")

    print(f"Wrote {len(queries)} queries to {args.out}")
    print("By region:", dict(sorted(by_reg.items())))
    print("By category:")
    for k, v in sorted(by_cat.items()):
        print(f"  {k:<22} {v}")


if __name__ == "__main__":
    main()
