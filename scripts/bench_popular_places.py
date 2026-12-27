#!/usr/bin/env python3
"""
Popular Place Shorthands, Metro Codes & Abbreviated-Context Benchmark (`texspace_txg`).

Evaluates everyday high-volume queries that are absent from street-address and third-party
holdout registries, catching regressions where city/country abbreviations or monolithic city
names land on random storefronts, states, or minor airstrips:
  1. `shorthand_search`: Bare metro/territory/country codes & IATA Resolution 763 metro codes
     (unfocused + out-of-viewport London focus on key codes like `nyc`, `sf`, `dc`, `hk`, `uae`).
  2. `world_metros_search`: Monolithic `"* City"` and major global city names (must resolve to
     `locality`/`region`, never a piecewise `venue`).
  3. `abbrev_context`: Street addresses and landmarks qualified by abbreviated city/state codes
     (`NYC`, `SF`, `DC`, `CHI`, `YTO`, `LA`, `GA`) across both `search` and `autocomplete`.
  4. `shorthand_autocomplete`: Typeahead autocomplete on popular codes (unfocused + London focus).
  5. `iata_hub_guard`: Canonical single-airport 3-letter IATA hub codes (`sfo`, `jfk`, `lax`,
     `lhr`, `dfw`, `slc`) across `search` and `autocomplete` (must stay on `campus` airports).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run

LONDON = (51.5074, -0.1278)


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


def case(
    slice_name: str,
    mode: str,
    query: str,
    lat: float,
    lon: float,
    max_err_m: float,
    allowed_layers: set[str],
    focus: tuple[float, float] | None = None,
) -> dict[str, Any]:
    return {
        "slice": slice_name,
        "mode": mode,
        "query": query,
        "lat": lat,
        "lon": lon,
        "max_err_m": max_err_m,
        "allowed_layers": sorted(allowed_layers),
        "focus": focus,
    }


def build_cases() -> list[dict[str, Any]]:
    cases: list[dict[str, Any]] = []
    loc = {"locality"}
    loc_reg = {"locality", "region"}
    ctry = {"country"}
    reg = {"region"}
    campus = {"campus"}
    addr_or_st = {"parcel", "address", "street"}
    poi_or_st = {"street", "neighbourhood", "landmark", "campus", "venue", "locality"}

    # 1. shorthand_search (36 cases)
    for q in ("nyc", "NYC"):
        cases.append(case("shorthand_search", "search", q, 40.7128, -74.0060, 25_000, loc))
        cases.append(case("shorthand_search", "search", q, 40.7128, -74.0060, 25_000, loc, LONDON))
    for q in ("sf", "SF"):
        cases.append(case("shorthand_search", "search", q, 37.7749, -122.4194, 25_000, loc))
        cases.append(case("shorthand_search", "search", q, 37.7749, -122.4194, 25_000, loc, LONDON))
    for foc in (None, LONDON):
        cases.append(case("shorthand_search", "search", "dc", 38.8951, -77.0364, 20_000, loc_reg, foc))
        cases.append(case("shorthand_search", "search", "hk", 22.3193, 114.1694, 30_000, loc_reg, foc))
        cases.append(case("shorthand_search", "search", "uae", 24.4539, 54.3773, 400_000, ctry, foc))
    cases.extend([
        case("shorthand_search", "search", "cdmx", 19.4326, -99.1332, 35_000, loc_reg),
        case("shorthand_search", "search", "hcmc", 10.8231, 106.6297, 35_000, loc_reg),
        case("shorthand_search", "search", "usa", 39.8283, -98.5795, 1_500_000, ctry),
        case("shorthand_search", "search", "uk", 54.0, -2.0, 900_000, ctry),
        case("shorthand_search", "search", "nz", -41.0, 173.0, 1_200_000, ctry),
        case("shorthand_search", "search", "nsw", -32.0, 147.0, 900_000, reg),
        # Official IATA Resolution 763 Multi-Airport Metropolitan Area Codes
        case("shorthand_search", "search", "tyo", 35.6762, 139.6503, 50_000, loc_reg),
        case("shorthand_search", "search", "lon", 51.5074, -0.1278, 30_000, loc_reg),
        case("shorthand_search", "search", "par", 48.8566, 2.3522, 30_000, loc_reg),
        case("shorthand_search", "search", "chi", 41.8781, -87.6298, 35_000, loc_reg),
        case("shorthand_search", "search", "was", 38.8951, -77.0364, 25_000, loc_reg),
        case("shorthand_search", "search", "yto", 43.6532, -79.3832, 35_000, loc_reg),
        case("shorthand_search", "search", "ymq", 45.5017, -73.5673, 35_000, loc_reg),
        case("shorthand_search", "search", "rom", 41.9028, 12.4964, 35_000, loc_reg),
        case("shorthand_search", "search", "mil", 45.4642, 9.1900, 35_000, loc_reg),
        case("shorthand_search", "search", "sto", 59.3293, 18.0686, 35_000, loc_reg),
        case("shorthand_search", "search", "mow", 55.7558, 37.6173, 40_000, loc_reg),
        case("shorthand_search", "search", "bjs", 39.9042, 116.4074, 50_000, loc_reg),
        case("shorthand_search", "search", "sel", 37.5665, 126.9780, 40_000, loc_reg),
        case("shorthand_search", "search", "osa", 34.6937, 135.5023, 40_000, loc_reg),
        case("shorthand_search", "search", "sao", -23.5505, -46.6333, 40_000, loc_reg),
        case("shorthand_search", "search", "rio", -22.9068, -43.1729, 40_000, loc_reg),
        case("shorthand_search", "search", "bue", -34.6037, -58.3816, 40_000, loc_reg),
    ])

    # 2. world_metros_search (16 cases)
    cases.extend([
        case("world_metros_search", "search", "New York City", 40.7128, -74.0060, 25_000, loc),
        case("world_metros_search", "search", "New York City", 40.7128, -74.0060, 25_000, loc, LONDON),
        case("world_metros_search", "search", "Mexico City", 19.4326, -99.1332, 35_000, loc_reg),
        case("world_metros_search", "search", "Ho Chi Minh City", 10.8231, 106.6297, 35_000, loc_reg),
        case("world_metros_search", "search", "Salt Lake City", 40.7608, -111.8910, 25_000, loc_reg),
        case("world_metros_search", "search", "Panama City", 8.9824, -79.5199, 25_000, loc_reg),
        case("world_metros_search", "search", "Quebec City", 46.8139, -71.2080, 25_000, loc_reg),
        case("world_metros_search", "search", "Kansas City", 39.0997, -94.5786, 30_000, loc_reg),
        case("world_metros_search", "search", "Oklahoma City", 35.4676, -97.5164, 30_000, loc_reg),
        case("world_metros_search", "search", "Kuwait City", 29.3759, 47.9774, 25_000, loc_reg),
        case("world_metros_search", "search", "Guatemala City", 14.6349, -90.5069, 25_000, loc_reg),
        case("world_metros_search", "search", "San Francisco", 37.7749, -122.4194, 25_000, loc_reg),
        case("world_metros_search", "search", "Los Angeles", 34.0522, -118.2437, 35_000, loc_reg),
        case("world_metros_search", "search", "Rio de Janeiro", -22.9068, -43.1729, 40_000, loc_reg),
        case("world_metros_search", "search", "São Paulo", -23.5505, -46.6333, 40_000, loc_reg),
        case("world_metros_search", "search", "Buenos Aires", -34.6037, -58.3816, 40_000, loc_reg),
    ])

    # 3. abbrev_context (14 cases)
    for mode in ("search", "autocomplete"):
        cases.extend([
            case("abbrev_context", mode, "350 5th Ave, NYC", 40.7484, -73.9857, 15_000, addr_or_st),
            case("abbrev_context", mode, "Times Square, NYC", 40.7580, -73.9855, 10_000, poi_or_st),
            case("abbrev_context", mode, "4865 Mission St, SF", 37.7204, -122.4375, 10_000, addr_or_st),
            case("abbrev_context", mode, "1600 Pennsylvania Ave NW, DC", 38.8977, -77.0365, 10_000, addr_or_st),
            case("abbrev_context", mode, "233 S Wacker Dr, CHI", 41.8789, -87.6359, 10_000, addr_or_st),
            case("abbrev_context", mode, "CN Tower, YTO", 43.6426, -79.3871, 10_000, poi_or_st),
        ])
    cases.extend([
        case("abbrev_context", "search", "New Orleans, LA", 29.9511, -90.0715, 25_000, poi_or_st),
        case("abbrev_context", "search", "100 Peachtree St, Atlanta, GA", 33.7568, -84.3880, 10_000, addr_or_st),
    ])

    # 4. shorthand_autocomplete (16 cases)
    for q in ("nyc", "NYC"):
        cases.append(case("shorthand_autocomplete", "autocomplete", q, 40.7128, -74.0060, 25_000, loc))
        cases.append(case("shorthand_autocomplete", "autocomplete", q, 40.7128, -74.0060, 25_000, loc, LONDON))
    for q in ("sf", "SF"):
        cases.append(case("shorthand_autocomplete", "autocomplete", q, 37.7749, -122.4194, 25_000, loc))
        cases.append(case("shorthand_autocomplete", "autocomplete", q, 37.7749, -122.4194, 25_000, loc, LONDON))
    cases.extend([
        case("shorthand_autocomplete", "autocomplete", "dc", 38.8951, -77.0364, 20_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "hk", 22.3193, 114.1694, 30_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "cdmx", 19.4326, -99.1332, 35_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "hcmc", 10.8231, 106.6297, 35_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "tyo", 35.6762, 139.6503, 50_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "yto", 43.6532, -79.3832, 35_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "ymq", 45.5017, -73.5673, 35_000, loc_reg),
        case("shorthand_autocomplete", "autocomplete", "bjs", 39.9042, 116.4074, 50_000, loc_reg),
    ])

    # 5. iata_hub_guard (14 cases)
    hubs = [
        ("sfo", 37.6213, -122.3790),
        ("jfk", 40.6413, -73.7781),
        ("lax", 33.9416, -118.4085),
        ("lhr", 51.4700, -0.4543),
        ("dfw", 32.8998, -97.0403),
        ("slc", 40.7899, -111.9791),
    ]
    for code, la, lo in hubs:
        cases.append(case("iata_hub_guard", "search", code, la, lo, 15_000, campus))
        cases.append(case("iata_hub_guard", "autocomplete", code, la, lo, 15_000, campus))
    cases.append(case("iata_hub_guard", "search", "sfo", 37.6213, -122.3790, 15_000, campus, LONDON))
    cases.append(case("iata_hub_guard", "search", "jfk", 40.6413, -73.7781, 15_000, campus, LONDON))

    return cases


def run_case(bin_path: Path, txg_db: Path, c: dict[str, Any]) -> dict[str, Any]:
    cmd = [
        str(bin_path),
        "txg",
        "--txg",
        str(txg_db),
        "--mode",
        c["mode"],
        "--limit",
        "3",
        "--json",
        c["query"],
    ]
    if c["focus"] is not None:
        fla, flo = c["focus"]
        cmd += ["--focus-lat", f"{fla:.5f}", "--focus-lon", f"{flo:.5f}"]
    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0 or not proc.stdout.strip():
        return {"case": c, "ok": False, "err_m": None, "top": None, "ms": ms, "reason": f"rc={proc.returncode}"}
    data = json.loads(proc.stdout)
    results = data.get("results") or []
    if not results:
        return {"case": c, "ok": False, "err_m": None, "top": None, "ms": ms, "reason": "empty"}
    top = results[0]
    err_m = haversine_m(float(top["lat"]), float(top["lon"]), c["lat"], c["lon"])
    layer = str(top.get("layer", ""))
    layer_ok = layer in c["allowed_layers"]
    dist_ok = err_m <= c["max_err_m"]
    ok = layer_ok and dist_ok
    reason = ""
    if not ok:
        parts = []
        if not layer_ok:
            parts.append(f"layer={layer} not in {c['allowed_layers']}")
        if not dist_ok:
            parts.append(f"dist={err_m/1000:.1f}km > {c['max_err_m']/1000:.1f}km")
        reason = "; ".join(parts)
    return {
        "case": c,
        "ok": ok,
        "err_m": err_m,
        "top": {
            "label": top.get("label", ""),
            "layer": layer,
            "score": top.get("score", 0.0),
            "shard_id": top.get("shard_id", ""),
        },
        "ms": ms,
        "bytes": int((data.get("range_stats") or {}).get("bytes_fetched", 0)),
        "reason": reason,
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Benchmark popular place shorthands, metro codes, and abbreviated-context queries.")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--report", type=Path, default=Path("eval/popular_places_report.md"))
    args = ap.parse_args()

    finish_evidence = start_run(args.report, args.txg_db, args.bin)
    cases = build_cases()
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        outcomes = list(pool.map(lambda c: run_case(args.bin, args.txg_db, c), cases))

    by_slice: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for o in outcomes:
        by_slice[o["case"]["slice"]].append(o)

    total = len(outcomes)
    passed = sum(1 for o in outcomes if o["ok"])
    lats = [o["ms"] for o in outcomes]
    failures = [o for o in outcomes if not o["ok"]]

    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    slice_order = [
        "shorthand_search",
        "world_metros_search",
        "abbrev_context",
        "shorthand_autocomplete",
        "iata_hub_guard",
    ]
    lines = [
        "# Popular Place Shorthands, Metro Codes & Abbreviated-Context Report",
        "",
        f"- **Updated:** {now}",
        f"- **TXG Archive:** `{args.txg_db}`",
        f"- **Queries evaluated:** {total} (search + autocomplete, unfocused + out-of-viewport London focus)",
        "",
        "## 1. Summary",
        "",
        "| Engine | Queries | Top-1 Pass | p50 ms | p95 ms |",
        "|---|---:|---:|---:|---:|",
        f"| **texspace_txg** | {total} | **{pct(passed, total)}** ({passed}/{total}) | {percentile(lats, 50):.1f} | {percentile(lats, 95):.1f} |",
        "",
        "## 2. Per-Slice Breakdown",
        "",
        "| Slice | Passed | Total | Top-1 Pass | p50 ms |",
        "|---|---:|---:|---:|---:|",
    ]
    for sl in slice_order:
        rows = by_slice[sl]
        sp = sum(1 for o in rows if o["ok"])
        slats = [o["ms"] for o in rows]
        lines.append(f"| `{sl}` | {sp} | {len(rows)} | {pct(sp, len(rows))} | {percentile(slats, 50):.1f} |")

    if failures:
        lines += [
            "",
            "## 3. Failures",
            "",
            "| Slice | Mode | Query | Focus | Top-1 Hit | Reason |",
            "|---|---|---|---|---|---|",
        ]
        for o in failures:
            c = o["case"]
            foc = f"{c['focus'][0]:.2f},{c['focus'][1]:.2f}" if c["focus"] else "none"
            top_s = f"{o['top']['label']} [{o['top']['layer']}] ({o['top']['shard_id']})" if o["top"] else "none"
            lines.append(f"| `{c['slice']}` | `{c['mode']}` | `{c['query']}` | {foc} | {top_s} | {o['reason']} |")

    lines.append("")
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text("\n".join(lines), encoding="utf-8")
    finish_evidence()
    print(f"Wrote {args.report}: {passed}/{total} ({pct(passed, total)}), p50={percentile(lats, 50):.1f}ms, p95={percentile(lats, 95):.1f}ms")
    for sl in slice_order:
        rows = by_slice[sl]
        sp = sum(1 for o in rows if o["ok"])
        print(f"  {sl:24s}: {sp:2d}/{len(rows):2d} ({pct(sp, len(rows))})")
    if failures:
        for o in failures:
            c = o["case"]
            print(f"  FAIL [{c['slice']}/{c['mode']}] {c['query']!r} foc={c['focus']}: {o['top']} ({o['reason']})")


if __name__ == "__main__":
    main()
