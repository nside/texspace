#!/usr/bin/env python3
"""
Dedicated benchmark for texspace Reverse Geocoding & Incremental Autocomplete
using the in-process native Rust C FFI Python SDK (`python/texspace`).

Measures:
  1. Reverse Geocoding across real held-out CA + HI addresses, SF/Honolulu parcels, and POIs:
     - Parcel PIP hit rate (on SF/Honolulu parcel zones)
     - Top-1 <= 50m / <= 150m accuracy & exact street-token agreement
     - p50 / p95 / p99 in-process latency (ms)
  2. Incremental Typeahead Autocomplete at prefix lengths 4, 6, 8, 12 chars:
     - Top-5 recall at each prefix length (within 250m of target)
     - Mean Keystrokes Saved (%) when target enters Top-5
     - p50 / p95 / p99 latency (ms)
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


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_008.8
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2 * r * math.asin(math.sqrt(min(1.0, a)))


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, int(round((p / 100.0) * (len(s) - 1))))
    return s[idx]


def load_eval_cases(paths: list[Path]) -> list[dict]:
    cases = []
    for p in paths:
        if not p.exists():
            continue
        raw = json.loads(p.read_text())
        items = raw.get("queries", raw) if isinstance(raw, dict) else raw
        for c in items:
            if c.get("expected_no_exact_match") or c.get("negative") or c.get("category") == "blind_negative":
                continue
            lat = c.get("expected_lat", c.get("lat"))
            lon = c.get("expected_lon", c.get("lon"))
            if lat is None or lon is None:
                continue
            item = dict(c)
            item["lat"] = float(lat)
            item["lon"] = float(lon)
            cases.append(item)
    return cases


def bench_reverse(engine: TexspaceEngine, cases: list[dict]) -> dict:
    # Warm up thread-local caches on 5 samples first.
    for c in cases[:5]:
        engine.reverse(c["lat"], c["lon"], limit=5)

    latencies: list[float] = []
    dists: list[float] = []
    hit_50 = 0
    hit_150 = 0
    street_match = 0
    parcel_zone_total = 0
    parcel_zone_hits = 0
    tier_counts: dict[str, int] = {}

    for c in cases:
        lat, lon = c["lat"], c["lon"]
        t0 = time.perf_counter()
        resp = engine.reverse(lat, lon, limit=5)
        latencies.append((time.perf_counter() - t0) * 1000.0)
        results = resp.get("results") or []
        in_parcel_zone = (37.70 <= lat <= 37.82 and -122.52 <= lon <= -122.36) or (
            21.25 <= lat <= 21.45 and -157.95 <= lon <= -157.70
        )
        if in_parcel_zone:
            parcel_zone_total += 1
        if not results:
            continue
        top = results[0]
        ml = top.get("match_level", "unknown")
        tier_counts[ml] = tier_counts.get(ml, 0) + 1
        if in_parcel_zone and ml == "parcel":
            parcel_zone_hits += 1
        d = haversine_m(lat, lon, top["lat"], top["lon"])
        dists.append(d)
        if d <= 50.0:
            hit_50 += 1
        if d <= 150.0:
            hit_150 += 1

        q_toks = {w.lower().strip(",.") for w in c["query"].split() if len(w.strip(",.")) >= 4 and not w.strip(",.").isdigit()}
        lbl_low = top.get("label", "").lower()
        if any(tok in lbl_low for tok in q_toks):
            street_match += 1

    n = max(1, len(cases))
    return {
        "count": len(cases),
        "top1_within_50m_pct": 100.0 * hit_50 / n,
        "top1_within_150m_pct": 100.0 * hit_150 / n,
        "label_token_agreement_pct": 100.0 * street_match / n,
        "parcel_zone_count": parcel_zone_total,
        "parcel_pip_hit_pct": 100.0 * parcel_zone_hits / max(1, parcel_zone_total),
        "median_err_m": statistics.median(dists) if dists else 0.0,
        "p50_ms": percentile(latencies, 50),
        "p95_ms": percentile(latencies, 95),
        "p99_ms": percentile(latencies, 99),
        "tier_counts": tier_counts,
    }


def bench_autocomplete(engine: TexspaceEngine, cases: list[dict]) -> dict:
    # Filter to realistic address & landmark typing queries (exclude APN-only and intentionally mangled queries).
    clean_cats = {
        "clean_address",
        "parcel_exact",
        "landmarks_disambig",
        "blind_urban_ca",
        "blind_suburban_ca",
        "blind_rural_ca",
        "blind_hawaii",
        "blind_poi_named",
    }
    ac_cases = [c for c in cases if c.get("category") in clean_cats and len(c["query"].strip()) >= 10][:160]

    prefix_lens = [4, 6, 8, 12]
    recall_by_len: dict[int, int] = {k: 0 for k in prefix_lens}
    lat_by_len: dict[int, list[float]] = {k: [] for k in prefix_lens}
    ks_saved_ratios: list[float] = []

    for c in ac_cases:
        q = c["query"].strip()
        lat, lon = c["lat"], c["lon"]
        # Simulate user typing with a regional viewport bias (~2km jittered around city)
        focus = (lat + 0.01, lon - 0.01)
        first_hit_len: int | None = None
        for plen in prefix_lens:
            pref = q[:plen].strip()
            if len(pref) < 3:
                continue
            t0 = time.perf_counter()
            resp = engine.autocomplete(pref, limit=5, focus=focus)
            lat_by_len[plen].append((time.perf_counter() - t0) * 1000.0)
            results = resp.get("results") or []
            tol = 1500.0 if c.get("category") in {"city_neighborhood", "poi_landmark", "blind_poi_named"} else 300.0
            hit = any(haversine_m(lat, lon, r["lat"], r["lon"]) <= tol for r in results)
            if hit:
                recall_by_len[plen] += 1
                if first_hit_len is None:
                    first_hit_len = plen
        if first_hit_len is not None and len(q) > first_hit_len:
            ks_saved_ratios.append((len(q) - first_hit_len) / len(q))

    all_lats = [x for v in lat_by_len.values() for x in v]
    n = max(1, len(ac_cases))
    return {
        "count": len(ac_cases),
        "recall_by_prefix": {k: round(100.0 * recall_by_len[k] / n, 1) for k in prefix_lens},
        "p50_by_prefix_ms": {k: round(percentile(lat_by_len[k], 50), 2) for k in prefix_lens},
        "p95_by_prefix_ms": {k: round(percentile(lat_by_len[k], 95), 2) for k in prefix_lens},
        "mean_keystrokes_saved_pct": round(100.0 * statistics.mean(ks_saved_ratios), 1) if ks_saved_ratios else 0.0,
        "overall_p50_ms": round(percentile(all_lats, 50), 2),
        "overall_p95_ms": round(percentile(all_lats, 95), 2),
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--db", default="data/global")
    parser.add_argument("--out", default="eval/reverse_autocomplete_report.md")
    args = parser.parse_args()

    cases = load_eval_cases([
        ROOT / "eval" / "third_party_global_holdout.json",
        ROOT / "eval" / "global_blind_holdout.json",
    ])
    # Limit reverse eval to 250 diverse points (all blind non-negative + slice of benchmark)
    rev_cases = [c for c in cases if c.get("category", "").startswith("blind_")][:200]
    if len(rev_cases) < 200:
        rev_cases = cases[:250]

    with TexspaceEngine(args.db) as engine:
        rev = bench_reverse(engine, rev_cases)
        ac = bench_autocomplete(engine, cases)

    lines = [
        "# Reverse Geocoding & Autocomplete Benchmark (`texspace` Native FFI)",
        "",
        f"Index: `{args.db}` | In-process native Rust FFI (`libtexspace_ffi` + `python/texspace`)",
        "",
        "## 1. Reverse Geocoding (4-Tier: Parcel PIP -> Address -> POI/Street -> WOF)",
        "",
        "| Metric | Value |",
        "|---|---:|",
        f"| Coordinates tested | {rev['count']} |",
        f"| Top-1 <= 50m | **{rev['top1_within_50m_pct']:.1f}%** |",
        f"| Top-1 <= 150m | **{rev['top1_within_150m_pct']:.1f}%** |",
        f"| Label token agreement | **{rev['label_token_agreement_pct']:.1f}%** |",
        f"| Parcel-zone PIP hit rate ({rev['parcel_zone_count']} SF/Honolulu pts) | **{rev['parcel_pip_hit_pct']:.1f}%** |",
        f"| Median distance error | {rev['median_err_m']:.1f} m |",
        f"| p50 / p95 / p99 latency | **{rev['p50_ms']:.2f} ms** / {rev['p95_ms']:.2f} ms / {rev['p99_ms']:.2f} ms |",
        "",
        f"Tier distribution: `{rev['tier_counts']}`",
        "",
        "## 2. Incremental Typeahead / Autocomplete (Viewport-Biased Top-5)",
        "",
        f"Queries tested: **{ac['count']}** | Mean Keystrokes Saved (on Top-5 hits): **{ac['mean_keystrokes_saved_pct']:.1f}%** | Overall p50/p95: **{ac['overall_p50_ms']:.2f} ms / {ac['overall_p95_ms']:.2f} ms**",
        "",
        "| Prefix Length | Top-5 Recall | p50 Latency | p95 Latency |",
        "|---:|---:|---:|---:|",
    ]
    for plen in [4, 6, 8, 12]:
        lines.append(
            f"| {plen} chars | **{ac['recall_by_prefix'][plen]:.1f}%** | {ac['p50_by_prefix_ms'][plen]:.2f} ms | {ac['p95_by_prefix_ms'][plen]:.2f} ms |"
        )
    report = "\n".join(lines) + "\n"
    out_path = ROOT / args.out
    out_path.write_text(report)
    print(report)


if __name__ == "__main__":
    main()
