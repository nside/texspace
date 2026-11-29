#!/usr/bin/env python3
"""
Multi-Country & US-50-State Global Benchmark for texspace3 (`data/global`).
Evaluates forward geocoding, international scripts (Kanji/German/French/UK/CA/AU/US),
prominence disambiguation, typo routing across shards, Plus Codes, direct coordinates,
and reverse geocoding using the in-process native Rust FFI Python SDK.
"""

from __future__ import annotations

import argparse
import json
import math
import statistics
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "python"))

from texspace import TexspaceEngine  # noqa: E402


GLOBAL_CASES = [
    # --- US (CA, HI, NY, TX, IL, WA, FL, DC, MA, CO) ---
    {"id": "us_ny_esb", "region": "US-NY", "query": "350 5th Ave, New York, NY 10118", "lat": 40.7484, "lon": -73.9857, "max_m": 250},
    {"id": "us_ny_tsq", "region": "US-NY", "query": "Times Square, New York, NY", "lat": 40.7580, "lon": -73.9855, "max_m": 500},
    {"id": "us_tx_cap", "region": "US-TX", "query": "1100 Congress Ave, Austin, TX 78701", "lat": 30.2747, "lon": -97.7403, "max_m": 250},
    {"id": "us_tx_hou", "region": "US-TX", "query": "1601 Smith St, Houston, TX 77002", "lat": 29.7544, "lon": -95.3702, "max_m": 250},
    {"id": "us_ca_sf", "region": "US-CA", "query": "4865 Mission St, San Francisco, CA 94112", "lat": 37.72047, "lon": -122.43765, "max_m": 100},
    {"id": "us_ca_conflict", "region": "US-CA", "query": "4865 Mission St 94112 Oakland", "lat": 37.72047, "lon": -122.43765, "max_m": 100},
    {"id": "us_hi_hon", "region": "US-HI", "query": "2250 Kalakaua Ave, Honolulu, HI 96815", "lat": 21.2793, "lon": -157.8286, "max_m": 250},
    {"id": "us_hi_diac", "region": "US-HI", "query": "Kāneʻohe, Hawaiʻi", "lat": 21.4057, "lon": -157.7894, "max_m": 4000},
    # --- UK (London) ---
    {"id": "gb_downing", "region": "GB", "query": "10 Downing Street, London, SW1A 2AA", "lat": 51.5034, "lon": -0.1276, "max_m": 250},
    {"id": "gb_baker", "region": "GB", "query": "221B Baker Street, London", "lat": 51.5238, "lon": -0.1585, "max_m": 300},
    {"id": "gb_typo", "region": "GB", "query": "10 Downing St Londn", "lat": 51.5034, "lon": -0.1276, "max_m": 350},
    {"id": "gb_tower", "region": "GB", "query": "Tower Bridge, London", "lat": 51.5055, "lon": -0.0754, "max_m": 600},
    # --- Germany (Berlin) ---
    {"id": "de_friedrich", "region": "DE", "query": "Friedrichstraße 43, 10117 Berlin", "lat": 52.5076, "lon": 13.3904, "max_m": 500},
    {"id": "de_decompound", "region": "DE", "query": "Friedrich Str 43 Berlin", "lat": 52.5076, "lon": 13.3904, "max_m": 500},
    {"id": "de_brandenburg", "region": "DE", "query": "Brandenburger Tor, Berlin", "lat": 52.5163, "lon": 13.3777, "max_m": 500},
    {"id": "de_alex", "region": "DE", "query": "Alexanderplatz, Berlin", "lat": 52.5219, "lon": 13.4132, "max_m": 800},
    {"id": "de_typo", "region": "DE", "query": "Berlnn", "lat": 52.5200, "lon": 13.4050, "max_m": 10000},
    # --- France (Paris) ---
    {"id": "fr_paris_bare", "region": "FR", "query": "Paris", "lat": 48.8566, "lon": 2.3522, "max_m": 10000},
    {"id": "fr_rivoli", "region": "FR", "query": "99 Rue de Rivoli, 75001 Paris", "lat": 48.8606, "lon": 2.3376, "max_m": 400},
    {"id": "fr_champs", "region": "FR", "query": "Avenue des Champs-Élysées, Paris", "lat": 48.8698, "lon": 2.3076, "max_m": 1500},
    {"id": "fr_eiffel", "region": "FR", "query": "Tour Eiffel, Paris", "lat": 48.8584, "lon": 2.2945, "max_m": 600},
    # --- Japan (Tokyo — Native Kanji + Romanized!) ---
    {"id": "jp_tokyo_kanji", "region": "JP", "query": "東京駅", "lat": 35.6812, "lon": 139.7671, "max_m": 600},
    {"id": "jp_tokyo_en", "region": "JP", "query": "Tokyo Station, Tokyo", "lat": 35.6812, "lon": 139.7671, "max_m": 600},
    {"id": "jp_shibuya_kanji", "region": "JP", "query": "東京都渋谷区", "lat": 35.6619, "lon": 139.7040, "max_m": 3000},
    {"id": "jp_shinjuku_en", "region": "JP", "query": "Shinjuku, Tokyo", "lat": 35.6938, "lon": 139.7034, "max_m": 3000},
    # --- Canada (Ontario) ---
    {"id": "ca_cn_tower", "region": "CA", "query": "290 Bremner Blvd, Toronto", "lat": 43.6426, "lon": -79.3871, "max_m": 350},
    {"id": "ca_ottawa", "region": "CA", "query": "111 Wellington St, Ottawa", "lat": 45.4236, "lon": -75.7009, "max_m": 400},
    # --- Australia (NSW) ---
    {"id": "au_opera", "region": "AU", "query": "Sydney Opera House, Sydney", "lat": -33.8568, "lon": 151.2153, "max_m": 600},
    {"id": "au_george", "region": "AU", "query": "200 George Street, Sydney", "lat": -33.8634, "lon": 151.2079, "max_m": 300},
    # --- Plus Codes & Direct Coordinates ---
    {"id": "olc_tokyo", "region": "OLC", "query": "8Q7XMQJ9+X7", "lat": 35.6812, "lon": 139.7671, "max_m": 250},
    {"id": "olc_googleplex", "region": "OLC", "query": "849VCWC8+R9", "lat": 37.4220, "lon": -122.0841, "max_m": 250},
    {"id": "coord_london", "region": "COORD", "query": "51.5034, -0.1276", "lat": 51.5034, "lon": -0.1276, "max_m": 50},
]

EXTRA_US50_CASES = [
    {"id": "us_il_chi", "shard": "us_il", "region": "US-IL", "query": "233 S Wacker Dr, Chicago, IL 60606", "lat": 41.8789, "lon": -87.6359, "max_m": 250},
    {"id": "us_wa_sea", "shard": "us_wa", "region": "US-WA", "query": "400 Broad St, Seattle, WA 98109", "lat": 47.6205, "lon": -122.3493, "max_m": 250},
    {"id": "us_fl_mia", "shard": "us_fl", "region": "US-FL", "query": "1001 Ocean Dr, Miami Beach, FL 33139", "lat": 25.7804, "lon": -80.1306, "max_m": 250},
    {"id": "us_dc_wh", "shard": "us_dc", "region": "US-DC", "query": "1600 Pennsylvania Ave NW, Washington, DC 20500", "lat": 38.8977, "lon": -77.0365, "max_m": 250},
    {"id": "us_ma_bos", "shard": "us_ma", "region": "US-MA", "query": "700 Boylston St, Boston, MA 02116", "lat": 42.3493, "lon": -71.0784, "max_m": 250},
    {"id": "us_co_den", "shard": "us_co", "region": "US-CO", "query": "1701 Wynkoop St, Denver, CO 80202", "lat": 39.7527, "lon": -104.9999, "max_m": 250},
    {"id": "us_ga_atl", "shard": "us_ga", "region": "US-GA", "query": "225 Baker St NW, Atlanta, GA 30313", "lat": 33.7634, "lon": -84.3951, "max_m": 250},
    {"id": "us_nv_lv", "shard": "us_nv", "region": "US-NV", "query": "3600 S Las Vegas Blvd, Las Vegas, NV 89109", "lat": 36.1126, "lon": -115.1767, "max_m": 350},
    {"id": "us_az_phx", "shard": "us_az", "region": "US-AZ", "query": "201 E Jefferson St, Phoenix, AZ 85004", "lat": 33.4457, "lon": -112.0712, "max_m": 250},
    {"id": "us_pa_phi", "shard": "us_pa", "region": "US-PA", "query": "520 Chestnut St, Philadelphia, PA 19106", "lat": 39.9489, "lon": -75.1500, "max_m": 250},
    {"id": "us_la_nola", "shard": "us_la", "region": "US-LA", "query": "700 Decatur St, New Orleans, LA 70116", "lat": 29.9574, "lon": -90.0629, "max_m": 250},
    {"id": "us_or_pdx", "shard": "us_or", "region": "US-OR", "query": "1005 W Burnside St, Portland, OR 97209", "lat": 45.5231, "lon": -122.6814, "max_m": 250},
]

EXTRA_GLOBAL_CASES = [
    # --- Tier-1 Europe, Asia, LatAm, Middle East, Africa, Oceania ---
    {"id": "nl_ams", "shard": "nl_nl", "region": "NL", "query": "Damrak 1, 1012 LG Amsterdam", "lat": 52.3779, "lon": 4.8970, "max_m": 400},
    {"id": "es_mad", "shard": "es_pt", "region": "ES", "query": "Puerta del Sol, Madrid", "lat": 40.4169, "lon": -3.7035, "max_m": 600},
    {"id": "it_rom", "shard": "it_it", "region": "IT", "query": "Colosseo, Roma", "lat": 41.8902, "lon": 12.4922, "max_m": 600},
    {"id": "ch_zrh", "shard": "ch_li", "region": "CH", "query": "Bahnhofstrasse 1, 8001 Zurich", "lat": 47.3672, "lon": 8.5396, "max_m": 600},
    {"id": "kr_seoul", "shard": "kr_kr", "region": "KR", "query": "서울특별시", "lat": 37.5665, "lon": 126.9780, "max_m": 8000},
    {"id": "sg_mbs", "shard": "sg_my", "region": "SG", "query": "Marina Bay Sands, Singapore", "lat": 1.2834, "lon": 103.8607, "max_m": 600},
    {"id": "in_taj", "shard": "in_north", "region": "IN", "query": "Taj Mahal, Agra", "lat": 27.1751, "lon": 78.0421, "max_m": 600},
    {"id": "mx_cdmx", "shard": "mx_mx", "region": "MX", "query": "Zocalo, Ciudad de Mexico", "lat": 19.4326, "lon": -99.1332, "max_m": 800},
    {"id": "br_sp", "shard": "br_se", "region": "BR", "query": "Avenida Paulista, Sao Paulo", "lat": -23.5614, "lon": -46.6559, "max_m": 1500},
    {"id": "ae_burj", "shard": "ae_gulf", "region": "AE", "query": "Burj Khalifa, Dubai", "lat": 25.1972, "lon": 55.2744, "max_m": 600},
    {"id": "za_cpt", "shard": "za_south_af", "region": "ZA", "query": "Table Mountain, Cape Town", "lat": -33.9628, "lon": 18.4098, "max_m": 3000},
    {"id": "nz_akl", "shard": "nz_nz", "region": "NZ", "query": "Sky Tower, Auckland", "lat": -36.8485, "lon": 174.7622, "max_m": 500},
    # --- Full Planet (China, Russia, SE Asia, Egypt, Kenya) ---
    {"id": "cn_bj", "shard": "cn_north", "region": "CN", "query": "北京市", "lat": 39.9042, "lon": 116.4074, "max_m": 10000},
    {"id": "cn_sh", "shard": "cn_east", "region": "CN", "query": "Shanghai", "lat": 31.2304, "lon": 121.4737, "max_m": 15000},
    {"id": "eg_cairo", "shard": "af_north", "region": "EG", "query": "Cairo", "lat": 30.0444, "lon": 31.2357, "max_m": 15000},
    {"id": "th_bkk", "shard": "sea_th_vn", "region": "TH", "query": "Bangkok", "lat": 13.7563, "lon": 100.5018, "max_m": 15000},
    {"id": "ru_msk", "shard": "ru_west", "region": "RU", "query": "Moscow", "lat": 55.7558, "lon": 37.6173, "max_m": 15000},
    {"id": "ke_nbo", "shard": "af_east", "region": "KE", "query": "Nairobi", "lat": -1.2921, "lon": 36.8219, "max_m": 15000},
]


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_008.8
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp, dl = math.radians(lat2 - lat1), math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2 * r * math.asin(math.sqrt(min(1.0, a)))


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default="data/global")
    parser.add_argument("--out", default="eval/global_report.md")
    args = parser.parse_args()

    with TexspaceEngine(args.db) as g:
        meta = g.meta()
        shard_ids = {s["name"] for s in meta["shards"]}
        cases = list(GLOBAL_CASES)
        for c in EXTRA_US50_CASES + EXTRA_GLOBAL_CASES:
            if c["shard"] in shard_ids:
                cases.append(c)

        # Pass 1: cold first-touch across shards (also primes OS mmap page cache)
        cold_lats = []
        for c in cases:
            t0 = time.perf_counter()
            g.search(c["query"], limit=3)
            cold_lats.append((time.perf_counter() - t0) * 1000.0)

        # Pass 2: warm steady-state latency + full accuracy audit
        rows = []
        lats = []
        passed_t1 = 0
        passed_t3 = 0
        for c in cases:
            t0 = time.perf_counter()
            resp = g.search(c["query"], limit=3, explain=True)
            ms = (time.perf_counter() - t0) * 1000.0
            lats.append(ms)
            res = resp.get("results") or []
            if res:
                d1 = haversine_m(c["lat"], c["lon"], res[0]["lat"], res[0]["lon"])
                best_d = min(haversine_m(c["lat"], c["lon"], r["lat"], r["lon"]) for r in res)
                ok1 = d1 <= c["max_m"]
                ok3 = best_d <= c["max_m"]
                top_lbl = res[0]["label"]
                ml = res[0]["match_level"]
            else:
                d1 = best_d = 99_999_999.0
                ok1 = ok3 = False
                top_lbl = "(none)"
                ml = "none"
            passed_t1 += int(ok1)
            passed_t3 += int(ok3)
            rows.append((c, ok1, ok3, d1, ml, top_lbl, ms, resp.get("routed_shards", [])))

        p50 = statistics.median(lats) if lats else 0.0
        p95 = sorted(lats)[min(len(lats) - 1, int(0.95 * len(lats)))] if lats else 0.0
        cold_p50 = statistics.median(cold_lats) if cold_lats else 0.0
        cold_p95 = sorted(cold_lats)[min(len(cold_lats) - 1, int(0.95 * len(cold_lats)))] if cold_lats else 0.0

    lines = [
        "# Global Multi-Country & Multi-Script Benchmark (`texspace3`)",
        "",
        f"- **Index:** `{args.db}` | **Router:** v{meta.get('router_schema_version')} | **Shards:** {len(meta['shards'])} | **Entities:** {meta['total_entities']:,}",
        f"- **Top-1 Pass:** **{passed_t1}/{len(cases)} ({100*passed_t1/len(cases):.1f}%)** | **Top-3 Pass:** **{passed_t3}/{len(cases)} ({100*passed_t3/len(cases):.1f}%)**",
        f"- **Latency (native FFI, warm):** **p50 = {p50:.2f} ms** | **p95 = {p95:.2f} ms** *(cold first-touch: p50 = {cold_p50:.2f} ms, p95 = {cold_p95:.2f} ms)*",
        "",
        "| ID | Region | Query | Top-1 | Err (m) | Level | Shards | ms | Top Label |",
        "|---|---|---|:---:|---:|---|---|---:|---|",
    ]
    for c, ok1, _ok3, d1, ml, lbl, ms, rsh in rows:
        status = "PASS" if ok1 else "FAIL"
        err_s = f"{d1:.0f}" if d1 < 1e7 else "miss"
        lines.append(
            f"| `{c['id']}` | {c['region']} | `{c['query']}` | **{status}** | {err_s} | `{ml}` | `{','.join(rsh)}` | {ms:.1f} | {lbl} |"
        )
    report = "\n".join(lines) + "\n"
    Path(args.out).write_text(report)
    print(report)


if __name__ == "__main__":
    main()
