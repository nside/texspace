#!/usr/bin/env python3
"""
Fetch authoritative county GIS Address Points for Hawaii (Honolulu/Oahu, Maui, Kauai,
and Hawaii Island when publicly queryable) into OpenAddresses CSV schema:
  `data/subset/oa/hawaii_county_addresses.csv`

All sources are public county government ArcGIS FeatureServices (zero credentials required).
Uses concurrent range pagination for ~20-35s total download time (~300k+ Hawaii rooftops).
"""

from __future__ import annotations

import csv
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

import requests

OUT_PATH = Path("data/subset/oa/hawaii_county_addresses.csv")


def get_layer_info(base_url: str) -> tuple[str, int, str] | None:
    """Resolve layer URL, maxRecordCount, and OID field name."""
    try:
        meta = requests.get(f"{base_url}?f=json", timeout=15).json()
        if "layers" in meta and meta["layers"]:
            lid = meta["layers"][0]["id"]
            base_url = f"{base_url.rstrip('/')}/{lid}"
            meta = requests.get(f"{base_url}?f=json", timeout=15).json()
        oid_field = meta.get("objectIdField") or "OBJECTID"
        for f in meta.get("fields", []):
            if f.get("type") == "esriFieldTypeOID":
                oid_field = f["name"]
                break
        max_rc = min(int(meta.get("maxRecordCount") or 2000), 2000)
        return base_url, max_rc, oid_field
    except Exception as e:
        print(f"  [warn] metadata failed for {base_url}: {e}", flush=True)
        return None


def fetch_oid_range(url: str, oid_field: str, lo: int, hi: int, fields: str) -> list[dict]:
    session = requests.Session()
    out: list[dict] = []
    cur = lo
    while cur <= hi:
        params = {
            "where": f"{oid_field} >= {cur} AND {oid_field} <= {hi}",
            "outFields": fields,
            "orderByFields": f"{oid_field} ASC",
            "outSR": "4326",
            "f": "json",
            "resultRecordCount": 2000,
        }
        for attempt in range(3):
            try:
                r = session.get(f"{url}/query", params=params, timeout=30)
                data = r.json()
                break
            except Exception:
                if attempt == 2:
                    return out
                time.sleep(0.5 * (attempt + 1))
        feats = data.get("features") or []
        if not feats:
            break
        out.extend(feats)
        last_oid = max(
            int(f["attributes"].get(oid_field) or f["attributes"].get(oid_field.lower()) or cur)
            for f in feats
        )
        if not data.get("exceededTransferLimit") or last_oid < cur:
            break
        cur = last_oid + 1
    return out


def fetch_county(name: str, base_url: str, fields: str, workers: int = 8) -> list[dict]:
    t0 = time.perf_counter()
    info = get_layer_info(base_url)
    if not info:
        return []
    url, _max_rc, oid_field = info
    try:
        stats = requests.get(
            f"{url}/query",
            params={
                "where": "1=1",
                "outStatistics": (
                    f'[{{"statisticType":"min","onStatisticField":"{oid_field}","outStatisticFieldName":"mn"}},'
                    f'{{"statisticType":"max","onStatisticField":"{oid_field}","outStatisticFieldName":"mx"}},'
                    f'{{"statisticType":"count","onStatisticField":"{oid_field}","outStatisticFieldName":"cnt"}}]'
                ),
                "f": "json",
            },
            timeout=20,
        ).json()
        attrs = stats["features"][0]["attributes"]
        mn = int(attrs["mn"] or 1)
        mx = int(attrs["mx"] or 0)
        cnt = int(attrs["cnt"] or 0)
    except Exception as e:
        print(f"  [warn] stats failed for {name}: {e}", flush=True)
        return []

    if cnt == 0 or mx < mn:
        return []

    print(f"[{name}] fetching {cnt:,} address points (OID {mn}..{mx}) with {workers} threads...", flush=True)
    chunk_size = max(2000, (mx - mn + 1) // (workers * 6))
    ranges = [(lo, min(mx, lo + chunk_size - 1)) for lo in range(mn, mx + 1, chunk_size)]

    all_feats: list[dict] = []
    with ThreadPoolExecutor(max_workers=workers) as ex:
        futs = [ex.submit(fetch_oid_range, url, oid_field, lo, hi, fields) for lo, hi in ranges]
        for fut in as_completed(futs):
            all_feats.extend(fut.result())

    print(f"[{name}] fetched {len(all_feats):,} features in {time.perf_counter()-t0:.1f}s", flush=True)
    return all_feats


def clean(val) -> str:
    if val is None:
        return ""
    return " ".join(str(val).strip().split())


def main() -> None:
    OUT_PATH.parent.mkdir(parents=True, exist_ok=True)
    seen: set[tuple[str, str, str]] = set()
    rows: list[tuple] = []

    def add_row(lon, lat, num, street, city, pc):
        num = clean(num)
        street = clean(street)
        city = clean(city)
        pc = clean(pc)[:5]
        if not num or not street or lat is None or lon is None:
            return
        if not (18.5 <= lat <= 22.8 and -161.0 <= lon <= -154.5):
            return
        key = (street.lower(), num.lower(), pc)
        if key in seen:
            return
        seen.add(key)
        rows.append((round(lon, 6), round(lat, 6), num, street, "", city, "", "HI", pc, "", ""))

    # 1. Honolulu / Oahu (205k rooftops)
    hon = fetch_county(
        "honolulu",
        "https://services.arcgis.com/tNJpAOha4mODLkXz/arcgis/rest/services/Cadastral_2020/FeatureServer/3",
        "objectid,full_number,housenumber,housesuffx,streetname,city,zip",
    )
    for f in hon:
        a = f.get("attributes") or {}
        g = f.get("geometry") or {}
        x, y = g.get("x"), g.get("y")
        st = clean(a.get("streetname"))
        city = clean(a.get("city"))
        pc = clean(a.get("zip"))
        full_n = clean(a.get("full_number"))
        hn = clean(a.get("housenumber"))
        suf = clean(a.get("housesuffx"))
        if full_n:
            add_row(x, y, full_n, st, city, pc)
            if suf and not full_n.lower().endswith(suf.lower()):
                add_row(x, y, f"{full_n}{suf}", st, city, pc)
        elif hn:
            add_row(x, y, f"{hn}{suf}" if suf else hn, st, city, pc)

    # 2. Maui County (77k rooftops)
    maui = fetch_county(
        "maui",
        "https://services3.arcgis.com/fsrDo0QMPlK9CkZD/arcgis/rest/services/Site_Address_Point/FeatureServer/0",
        "OBJECTID,HOUSENUMBER,ADDRNUMSUF,FULLNAME,CITY,POSTALCODE",
    )
    for f in maui:
        a = f.get("attributes") or {}
        g = f.get("geometry") or {}
        x, y = g.get("x"), g.get("y")
        hn = clean(a.get("HOUSENUMBER"))
        suf = clean(a.get("ADDRNUMSUF"))
        st = clean(a.get("FULLNAME"))
        city = clean(a.get("CITY"))
        pc = clean(a.get("POSTALCODE"))
        if hn:
            add_row(x, y, hn, st, city, pc)
            if suf and not hn.lower().endswith(suf.lower()):
                add_row(x, y, f"{hn}{suf}", st, city, pc)

    # 3. Kauai County (24k rooftops)
    kauai = fetch_county(
        "kauai",
        "https://services1.arcgis.com/0DaVqrPt2eyXUS9g/arcgis/rest/services/View_Address_Points/FeatureServer/0",
        "OBJECTID,ST_NUM,DIRPRE,FEANME,FEATYP,DIRSUF,MCOMM",
    )
    for f in kauai:
        a = f.get("attributes") or {}
        g = f.get("geometry") or {}
        x, y = g.get("x"), g.get("y")
        hn = clean(a.get("ST_NUM"))
        st = " ".join(
            p for p in [clean(a.get("DIRPRE")), clean(a.get("FEANME")), clean(a.get("FEATYP")), clean(a.get("DIRSUF"))] if p
        )
        city = clean(a.get("MCOMM"))
        add_row(x, y, hn, st, city, "")

    # 4. Hawaii County / Big Island (~96k rooftops, layer 2: ADDRESSNUM, ADDRESSSUF, SDIRPRE, SFEANME, SFEATYP, SDIRSUF, ZIPCODE)
    hi_isl = fetch_county(
        "hawaii_island",
        "https://services1.arcgis.com/C2LPusZs5OXNGFDn/arcgis/rest/services/Address_Points/FeatureServer",
        "OBJECTID,ADDRESSNUM,ADDRESSSUF,SDIRPRE,SFEANME,SFEATYP,SDIRSUF,ZIPCODE",
    )
    for f in hi_isl:
        a = f.get("attributes") or {}
        g = f.get("geometry") or {}
        x, y = g.get("x"), g.get("y")
        hn = clean(a.get("ADDRESSNUM"))
        suf = clean(a.get("ADDRESSSUF"))
        st = " ".join(
            p
            for p in [
                clean(a.get("SDIRPRE")),
                clean(a.get("SFEANME")),
                clean(a.get("SFEATYP")),
                clean(a.get("SDIRSUF")),
            ]
            if p
        )
        pc = clean(a.get("ZIPCODE"))
        if hn and st:
            add_row(x, y, hn, st, "", pc)
            if suf and not hn.lower().endswith(suf.lower()):
                add_row(x, y, f"{hn}{suf}", st, "", pc)
            # Big Island rural tax-zone addresses are stored concatenated (e.g. "835366" for "83-5366",
            # "731428" for "73-1428", "151234" for "15-1234"): index the hyphenated form too when 5-6 digits.
            if hn.isdigit() and len(hn) in (5, 6):
                hyph = f"{hn[:2]}-{hn[2:]}"
                add_row(x, y, hyph, st, "", pc)
                if suf:
                    add_row(x, y, f"{hyph}{suf}", st, "", pc)

    with open(OUT_PATH, "w", newline="") as fp:
        w = csv.writer(fp)
        w.writerow(["LON", "LAT", "NUMBER", "STREET", "UNIT", "CITY", "DISTRICT", "REGION", "POSTCODE", "ID", "HASH"])
        w.writerows(rows)

    print(
        f"[hawaii_county_addresses] wrote {len(rows):,} unique Hawaii county rooftops -> {OUT_PATH} "
        f"({OUT_PATH.stat().st_size / (1024*1024):.1f} MB)",
        flush=True,
    )


if __name__ == "__main__":
    main()
