#!/usr/bin/env python3
"""Evaluate texspace on the MESSY STREETS benchmark (Gaere & von Wangenheim, ACM SIGSPATIAL '26).

Strictly follows the MESSY STREETS measurement protocol:
  - Verbatim `input` strings submitted out-of-the-box with zero query preprocessing
    or provider-specific tuning.
  - Strict exact geohash cell match at precisions GH1 (+/- 2,500 km), GH4 (+/- 20 km),
    and GH6 (+/- 0.6 km), plus Candidate Return Rate (CRR).
  - Reproduces:
      1. Paper Table 4 (`release_gold_geohash6_{1..10}`, 10 runs x 100 = 1,000 queries,
         reported as mean +/- 2 SEM) compared directly against the 12 published paper
         baselines in `artifact/data/expected/table4.json`.
      2. Paper Table 5 (Gold & Silver x Low/High surface-form divergence, 4 x 10 runs x 100
         = 4,000 queries, mean +/- 2 SEM) compared against `artifact/data/expected/table5.json`.
      3. Full 10,000-query Gold tier (`release_gold_10k_final.jsonl.gz`) with CRR, GH1, GH4,
         GH6, Haversine distance quantiles (P50/P75/P90/P95), and throughput.

Dataset repository: https://github.com/EdGaere/MessyStreets
Citation:
  Edward Gaere and Florian von Wangenheim. 2026. MESSY STREETS: A Benchmark for Geocoding
  Real-World Addresses. In Proceedings of the 34th ACM International Conference on Advances
  in Geographic Information Systems (SIGSPATIAL '26), doi:10.1145/3841645.3843362.
"""

from __future__ import annotations

import argparse
import gzip
import json
import math
import shlex
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_REPO = ROOT / "eval" / "cache" / "messy_streets"
DEFAULT_DB = ROOT / "data" / "txg_planet_v4"
DEFAULT_BIN = ROOT / "target" / "release" / "texspace"
DEFAULT_REPORT = ROOT / "eval" / "txg_messy_streets_report.md"
SQLITE_REPORT = ROOT / "eval" / "messy_streets_report.md"

_GH_ALPHABET = "0123456789bcdefghjkmnpqrstuvwxyz"
_GH_MAP = {c: i for i, c in enumerate(_GH_ALPHABET)}


def geohash_encode(lat: float, lon: float, precision: int = 10) -> str:
    """Standard base-32 Geohash encoder matching python-geohash / pygeohash."""
    lat_lo, lat_hi = -90.0, 90.0
    lon_lo, lon_hi = -180.0, 180.0
    is_lon = True
    bit = 0
    ch = 0
    out: list[str] = []
    while len(out) < precision:
        if is_lon:
            mid = 0.5 * (lon_lo + lon_hi)
            if lon >= mid:
                ch |= 1 << (4 - bit)
                lon_lo = mid
            else:
                lon_hi = mid
        else:
            mid = 0.5 * (lat_lo + lat_hi)
            if lat >= mid:
                ch |= 1 << (4 - bit)
                lat_lo = mid
            else:
                lat_hi = mid
        is_lon = not is_lon
        if bit < 4:
            bit += 1
        else:
            out.append(_GH_ALPHABET[ch])
            bit = 0
            ch = 0
    return "".join(out)


def geohash_decode(gh: str) -> tuple[float, float]:
    lat_lo, lat_hi = -90.0, 90.0
    lon_lo, lon_hi = -180.0, 180.0
    is_lon = True
    for c in gh.lower():
        v = _GH_MAP[c]
        for shift in (4, 3, 2, 1, 0):
            bit = (v >> shift) & 1
            if is_lon:
                mid = 0.5 * (lon_lo + lon_hi)
                if bit:
                    lon_lo = mid
                else:
                    lon_hi = mid
            else:
                mid = 0.5 * (lat_lo + lat_hi)
                if bit:
                    lat_lo = mid
                else:
                    lat_hi = mid
            is_lon = not is_lon
    return 0.5 * (lat_lo + lat_hi), 0.5 * (lon_lo + lon_hi)


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(math.sqrt(min(1.0, a)))


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return float("nan")
    s = sorted(vals)
    idx = (len(s) - 1) * p
    lo = int(math.floor(idx))
    hi = min(len(s) - 1, lo + 1)
    frac = idx - lo
    return s[lo] * (1.0 - frac) + s[hi] * frac


def ensure_repo(repo_dir: Path) -> None:
    if (repo_dir / "release_gold_10k_final.jsonl.gz").exists():
        return
    repo_dir.parent.mkdir(parents=True, exist_ok=True)
    print(f"[messy-streets] cloning EdGaere/MessyStreets -> {repo_dir} ...", flush=True)
    subprocess.run(
        ["git", "clone", "--depth", "1", "https://github.com/EdGaere/MessyStreets.git", str(repo_dir)],
        check=True,
    )


def run_texspace_batch(
    texspace_bin: Path,
    db_path: Path,
    queries: list[tuple[str, str]],
    threads: int,
) -> tuple[dict[str, dict], float]:
    """Run verbatim queries through `texspace batch --limit 1 --compact`, returning id -> response."""
    with tempfile.NamedTemporaryFile("w", suffix=".ndjson", encoding="utf-8", delete=False) as fin:
        in_path = Path(fin.name)
        for qid, text in queries:
            fin.write(json.dumps({"id": qid, "query": text}, ensure_ascii=False) + "\n")
    out_path = in_path.with_suffix(".out.ndjson")
    t0 = time.perf_counter()
    try:
        subprocess.run(
            [
                str(texspace_bin),
                "batch",
                "--db",
                str(db_path),
                "--input",
                str(in_path),
                "--output",
                str(out_path),
                "--limit",
                "1",
                "--threads",
                str(threads),
                "--compact",
            ],
            check=True,
        )
        elapsed = time.perf_counter() - t0
        preds: dict[str, dict] = {}
        with out_path.open("r", encoding="utf-8") as fout:
            for line in fout:
                line = line.strip()
                if not line:
                    continue
                rec = json.loads(line)
                preds[str(rec["id"])] = rec
        return preds, elapsed
    finally:
        in_path.unlink(missing_ok=True)
        out_path.unlink(missing_ok=True)


def score_rows(rows: list[dict], preds: dict[str, dict], id_prefix: str = "") -> dict:
    """Compute exact MESSY STREETS metrics (CRR, GH1, GH4, GH6) + Haversine quantiles."""
    n = len(rows)
    found = 0
    gh1 = 0
    gh4 = 0
    gh6 = 0
    dists_m: list[float] = []
    latencies_ms: list[float] = []
    for i, row in enumerate(rows):
        qid = f"{id_prefix}{i}"
        rec = preds.get(qid, {})
        if "ms" in rec and rec["ms"] is not None:
            latencies_ms.append(float(rec["ms"]))
        results = rec.get("results") or []
        target_gh = (row.get("aux", {}).get("geohash10") or row["target"]).lower()
        if not results:
            continue
        found += 1
        top = results[0]
        pred_gh = geohash_encode(float(top["lat"]), float(top["lon"]), 10)
        if pred_gh[:1] == target_gh[:1]:
            gh1 += 1
        if pred_gh[:4] == target_gh[:4]:
            gh4 += 1
        if pred_gh[:6] == target_gh[:6]:
            gh6 += 1
        tlat, tlon = geohash_decode(target_gh)
        dists_m.append(haversine_m(float(top["lat"]), float(top["lon"]), tlat, tlon))
    return {
        "n": n,
        "crr": 100.0 * found / n if n else 0.0,
        "gh1": 100.0 * gh1 / n if n else 0.0,
        "gh4": 100.0 * gh4 / n if n else 0.0,
        "gh6": 100.0 * gh6 / n if n else 0.0,
        "dists_m": dists_m,
        "latencies_ms": latencies_ms,
    }


def mean_and_2sem(vals: list[float]) -> tuple[float, float]:
    mean = statistics.mean(vals)
    if len(vals) < 2:
        return mean, 0.0
    sem = statistics.stdev(vals) / math.sqrt(len(vals))
    return mean, 2.0 * sem


def load_jsonl_gz(path: Path, limit: int | None = None) -> list[dict]:
    out: list[dict] = []
    with gzip.open(path, "rt", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            out.append(json.loads(line))
            if limit is not None and len(out) >= limit:
                break
    return out


def eval_10run_suite(
    repo_dir: Path,
    suite_prefix: str,
    texspace_bin: Path,
    db_path: Path,
    threads: int,
    n_per_run: int = 100,
) -> dict:
    """Evaluate a 10-run x N=100 MESSY STREETS suite matching the paper's exact protocol."""
    bench_root = repo_dir / "artifact" / "src" / "phd" / "benchmarks" / "messy_streets"
    runs_rows: list[list[dict]] = []
    all_queries: list[tuple[str, str]] = []
    for run in range(1, 11):
        p = bench_root / f"{suite_prefix}_{run}" / "benchmark.jsonl.gz"
        rows = load_jsonl_gz(p, limit=n_per_run)
        runs_rows.append(rows)
        for i, row in enumerate(rows):
            all_queries.append((f"r{run}_{i}", row["input"]))
    preds, elapsed = run_texspace_batch(texspace_bin, db_path, all_queries, threads)
    per_run = [score_rows(rows, preds, id_prefix=f"r{run}_") for run, rows in enumerate(runs_rows, 1)]
    all_dists = [d for r in per_run for d in r["dists_m"]]
    all_ms = [m for r in per_run for m in r["latencies_ms"]]
    return {
        "runs": len(per_run),
        "total_n": sum(r["n"] for r in per_run),
        "crr": mean_and_2sem([r["crr"] for r in per_run]),
        "gh1": mean_and_2sem([r["gh1"] for r in per_run]),
        "gh4": mean_and_2sem([r["gh4"] for r in per_run]),
        "gh6": mean_and_2sem([r["gh6"] for r in per_run]),
        "elapsed_s": elapsed,
        "p50_m": percentile(all_dists, 0.50),
        "p75_m": percentile(all_dists, 0.75),
        "p90_m": percentile(all_dists, 0.90),
        "p95_m": percentile(all_dists, 0.95),
        "ms_p50": percentile(all_ms, 0.50),
        "ms_p95": percentile(all_ms, 0.95),
    }


def fmt_pm(mean_sem: tuple[float, float]) -> str:
    return f"{mean_sem[0]:.1f}% ±{mean_sem[1]:.1f}"


def fmt_dist(m: float) -> str:
    if math.isnan(m):
        return "n/a"
    return f"{m/1000.0:.2f} km" if m >= 1000.0 else f"{m:.1f} m"


def report_target(db: Path, report: Path | None) -> tuple[Path, str]:
    # Match the batch CLI's engine selection and check the actual archive version.
    router = db / "router.txg"
    txg = router.is_file() or db.suffix.lower() == ".txg"
    if not txg and db.resolve() == DEFAULT_DB.resolve():
        raise ValueError(f"Missing {router}")
    if txg:
        with (router if router.is_file() else db).open("rb") as f:
            if f.read(8) not in (b"TXGR\x04\0\0\0", b"TXGS\x04\0\0\0"):
                raise ValueError("MESSY STREETS requires TXG v4 archives")
    report = report or (DEFAULT_REPORT if txg else SQLITE_REPORT)
    if report.resolve() == (SQLITE_REPORT if txg else DEFAULT_REPORT).resolve():
        raise ValueError("Benchmark engine and report path do not match")
    return report, "texspace (TXG v4)" if txg else "texspace (SQLite)"


def main() -> None:
    parser = argparse.ArgumentParser(description="Benchmark texspace on MESSY STREETS (SIGSPATIAL '26)")
    parser.add_argument("--repo", type=Path, default=DEFAULT_REPO, help="Local EdGaere/MessyStreets checkout")
    parser.add_argument("--db", type=Path, default=DEFAULT_DB, help="texspace partitioned DB path")
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN, help="texspace release binary")
    parser.add_argument("--threads", type=int, default=0, help="Worker threads for texspace batch (0=all cores)")
    parser.add_argument("--skip-full-10k", action="store_true", help="Skip the full 10,000-query Gold tier run")
    parser.add_argument("--skip-table5", action="store_true", help="Skip the 4,000-query Table 5 divergence slices")
    parser.add_argument("--report", type=Path, help="Output Markdown report path (defaults to the selected engine's report)")
    args = parser.parse_args()
    try:
        args.report, engine = report_target(args.db, args.report)
    except (ValueError, OSError) as exc:
        parser.error(str(exc))
    record_success = start_run(
        args.report, args.db, args.bin,
        full_suite=not args.skip_full_10k and not args.skip_table5,
    )

    ensure_repo(args.repo)
    if not args.bin.exists():
        raise SystemExit(f"Missing texspace binary at {args.bin} — run `cargo build --release --bin texspace`")

    # Sanity-check our geohash encoder against the dataset's own geohash10 roundtrip
    sample_gold = load_jsonl_gz(args.repo / "release_gold_10k_final.jsonl.gz", limit=5)
    for row in sample_gold:
        gh10 = row["aux"]["geohash10"]
        la, lo = geohash_decode(gh10)
        assert geohash_encode(la, lo, 10) == gh10, f"geohash roundtrip mismatch on {gh10}"

    print("[messy-streets] running Paper Table 4 exact slices (10 runs x 100 = 1,000 Gold verbatim addresses)...", flush=True)
    t4_res = eval_10run_suite(args.repo, "release_gold_geohash6", args.bin, args.db, args.threads)
    print(
        f"  [Table 4] CRR={fmt_pm(t4_res['crr'])}  GH1={fmt_pm(t4_res['gh1'])}  "
        f"GH4={fmt_pm(t4_res['gh4'])}  GH6={fmt_pm(t4_res['gh6'])}  "
        f"median={fmt_dist(t4_res['p50_m'])}  wall={t4_res['elapsed_s']:.1f}s",
        flush=True,
    )

    t5_results: dict[str, dict] = {}
    if not args.skip_table5:
        t5_suites = [
            ("gold_low_div", "release_gold_high_trigrams_2_geohash6", "Gold / Low divergence"),
            ("gold_high_div", "release_gold_low_trigrams_2_geohash6", "Gold / High divergence"),
            ("silver_low_div", "release_silver_high_trigrams_2_geohash6", "Silver / Low divergence"),
            ("silver_high_div", "release_silver_low_trigrams_2_geohash6", "Silver / High divergence"),
        ]
        for key, prefix, label in t5_suites:
            print(f"[messy-streets] running Paper Table 5 slice: {label} (10 runs x 100 = 1,000)...", flush=True)
            res = eval_10run_suite(args.repo, prefix, args.bin, args.db, args.threads)
            t5_results[key] = res
            print(
                f"  [{label}] CRR={fmt_pm(res['crr'])}  GH1={fmt_pm(res['gh1'])}  "
                f"GH4={fmt_pm(res['gh4'])}  GH6={fmt_pm(res['gh6'])}  wall={res['elapsed_s']:.1f}s",
                flush=True,
            )

    full_10k_res: dict | None = None
    if not args.skip_full_10k:
        print("[messy-streets] running full 10,000-query Gold tier (`release_gold_10k_final.jsonl.gz`)...", flush=True)
        gold_10k = load_jsonl_gz(args.repo / "release_gold_10k_final.jsonl.gz")
        queries_10k = [(f"g_{i}", r["input"]) for i, r in enumerate(gold_10k)]
        preds_10k, elapsed_10k = run_texspace_batch(args.bin, args.db, queries_10k, args.threads)
        sc = score_rows(gold_10k, preds_10k, id_prefix="g_")
        dists = sc["dists_m"]
        within_50 = 100.0 * sum(1 for d in dists if d <= 50.0) / sc["n"]
        within_250 = 100.0 * sum(1 for d in dists if d <= 250.0) / sc["n"]
        within_1k = 100.0 * sum(1 for d in dists if d <= 1000.0) / sc["n"]
        within_2500 = 100.0 * sum(1 for d in dists if d <= 2500.0) / sc["n"]
        full_10k_res = {
            **sc,
            "elapsed_s": elapsed_10k,
            "qps": sc["n"] / max(elapsed_10k, 1e-6),
            "p50_m": percentile(dists, 0.50),
            "p75_m": percentile(dists, 0.75),
            "p90_m": percentile(dists, 0.90),
            "p95_m": percentile(dists, 0.95),
            "ms_p50": percentile(sc["latencies_ms"], 0.50),
            "ms_p95": percentile(sc["latencies_ms"], 0.95),
            "within_50": within_50,
            "within_250": within_250,
            "within_1k": within_1k,
            "within_2500": within_2500,
        }
        print(
            f"  [Full Gold 10k] CRR={sc['crr']:.1f}%  GH1={sc['gh1']:.1f}%  GH4={sc['gh4']:.1f}%  "
            f"GH6={sc['gh6']:.1f}%  <=250m={within_250:.1f}%  <=1km={within_1k:.1f}%  "
            f"median={fmt_dist(full_10k_res['p50_m'])}  ({full_10k_res['qps']:.1f} qps in {elapsed_10k:.1f}s)",
            flush=True,
        )

    # Load published paper baselines from artifact/data/expected/table4.json & table5.json
    t4_ref = json.loads((args.repo / "artifact" / "data" / "expected" / "table4.json").read_text())
    t5_ref = json.loads((args.repo / "artifact" / "data" / "expected" / "table5.json").read_text())

    lines: list[str] = [
        "# MESSY STREETS Benchmark Report (`texspace`)",
        "",
        "- **Benchmark:** [MESSY STREETS](https://github.com/EdGaere/MessyStreets) (Edward Gaere & Florian von Wangenheim, ACM SIGSPATIAL '26, `doi:10.1145/3841645.3843362`)",
        "- **Protocol:** Verbatim web addresses from the 2024 Web Data Commons corpus submitted out-of-the-box with zero preprocessing or tuning (`texspace batch --limit 1`, default `balanced` profile). Strict exact geohash cell matching (no neighbor forgiveness).",
        "- **Baselines:** Paper Table 4 & Table 5 published baselines (`mean ± 2 SEM` over 10 runs × 100 addresses) loaded directly from `EdGaere/MessyStreets/artifact/data/expected/table{4,5}.json`.",
        "",
        "## Paper Table 4 — Gold Tier (10 runs × 100 = 1,000 verbatim web addresses)",
        "",
        "| Geocoder | Type | CRR (Found) | GH1 (±2,500 km) | GH4 (±20 km) | GH6 (±0.6 km) |",
        "|---|---|---:|---:|---:|---:|",
    ]

    # Sort all rows by GH6 descending
    t4_rows = [
        (
            f"**{engine}**",
            "Self-hosted / MIT",
            t4_res["crr"][0],
            t4_res["crr"][1],
            t4_res["gh1"][0],
            t4_res["gh1"][1],
            t4_res["gh4"][0],
            t4_res["gh4"][1],
            t4_res["gh6"][0],
            t4_res["gh6"][1],
            True,
        )
    ]
    kind_map = {
        "Pelias API": "Open-source / ES",
        "Komoot Photon API": "Open-source / ES",
        "Nominatim API": "Open-source / PG",
    }
    for name, vals in t4_ref["values"].items():
        clean_name = " ".join(name.split())
        t4_rows.append(
            (
                clean_name,
                kind_map.get(clean_name, "Commercial API"),
                vals["CRR"]["mean"],
                vals["CRR"]["sem"],
                vals["GH1"]["mean"],
                vals["GH1"]["sem"],
                vals["GH4"]["mean"],
                vals["GH4"]["sem"],
                vals["GH6"]["mean"],
                vals["GH6"]["sem"],
                False,
            )
        )
    t4_rows.sort(key=lambda r: r[8], reverse=True)
    for name, kind, crr_m, crr_s, g1_m, g1_s, g4_m, g4_s, g6_m, g6_s, is_us in t4_rows:
        b = "**" if is_us else ""
        lines.append(
            f"| {name} | {kind} | {b}{crr_m:.1f}% ±{crr_s:.1f}{b} | "
            f"{b}{g1_m:.1f}% ±{g1_s:.1f}{b} | {b}{g4_m:.1f}% ±{g4_s:.1f}{b} | "
            f"{b}{g6_m:.1f}% ±{g6_s:.1f}{b} |"
        )
    lines.extend(
        [
            "",
            f"*`texspace` Table 4 spatial distance quantiles (1,000 queries): median **{fmt_dist(t4_res['p50_m'])}**, P75 {fmt_dist(t4_res['p75_m'])}, P90 {fmt_dist(t4_res['p90_m'])}, P95 {fmt_dist(t4_res['p95_m'])}; wall {t4_res['elapsed_s']:.1f} s ({t4_res['total_n']/max(t4_res['elapsed_s'],1e-6):.1f} QPS parallel across all cores).*",
            "",
            "*Note: For additional open-source context, `open-geocode` (`og`, opengeocode.com) separately self-reports Gold-tier MESSY STREETS scores of `100.0%` CRR / `99.1%` GH1 / `93.9%` GH4 / `78.0%` GH6.*",
            "",
        ]
    )

    if t5_results:
        lines.extend(
            [
                "## Paper Table 5 — Surface-Form Divergence & Component Verification (4 × 1,000 queries)",
                "",
                "| Geocoder | Gold Low-Div CRR | Gold Low-Div GH6 | Gold High-Div CRR | Gold High-Div GH6 | Silver Low-Div CRR | Silver Low-Div GH6 | Silver High-Div CRR | Silver High-Div GH6 |",
                "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
                (
                    f"| **{engine}** "
                    f"| **{fmt_pm(t5_results['gold_low_div']['crr'])}** | **{fmt_pm(t5_results['gold_low_div']['gh6'])}** "
                    f"| **{fmt_pm(t5_results['gold_high_div']['crr'])}** | **{fmt_pm(t5_results['gold_high_div']['gh6'])}** "
                    f"| **{fmt_pm(t5_results['silver_low_div']['crr'])}** | **{fmt_pm(t5_results['silver_low_div']['gh6'])}** "
                    f"| **{fmt_pm(t5_results['silver_high_div']['crr'])}** | **{fmt_pm(t5_results['silver_high_div']['gh6'])}** |"
                ),
            ]
        )
        for name, tiers in t5_ref["values"].items():
            g = tiers["gold"]
            s = tiers["silver"]
            lines.append(
                f"| {' '.join(name.split())} "
                f"| {g['Low divergence CRR']['mean']:.1f}% ±{g['Low divergence CRR']['sem']:.1f} "
                f"| {g['Low divergence GH6']['mean']:.1f}% ±{g['Low divergence GH6']['sem']:.1f} "
                f"| {g['High divergence CRR']['mean']:.1f}% ±{g['High divergence CRR']['sem']:.1f} "
                f"| {g['High divergence GH6']['mean']:.1f}% ±{g['High divergence GH6']['sem']:.1f} "
                f"| {s['Low divergence CRR']['mean']:.1f}% ±{s['Low divergence CRR']['sem']:.1f} "
                f"| {s['Low divergence GH6']['mean']:.1f}% ±{s['Low divergence GH6']['sem']:.1f} "
                f"| {s['High divergence CRR']['mean']:.1f}% ±{s['High divergence CRR']['sem']:.1f} "
                f"| {s['High divergence GH6']['mean']:.1f}% ±{s['High divergence GH6']['sem']:.1f} |"
            )
        lines.append("")

    if full_10k_res:
        lines.extend(
            [
                "## Full Gold Tier (`release_gold_10k_final.jsonl.gz` — all 10,000 verbatim web addresses)",
                "",
                "| Metric | Value |",
                "|---|---:|",
                f"| Queries evaluated | {full_10k_res['n']:,} |",
                f"| Candidate Return Rate (CRR) | **{full_10k_res['crr']:.2f}%** |",
                f"| Geohash 1 (±2,500 km) | **{full_10k_res['gh1']:.2f}%** |",
                f"| Geohash 4 (±20 km) | **{full_10k_res['gh4']:.2f}%** |",
                f"| Geohash 6 (±0.6 km) | **{full_10k_res['gh6']:.2f}%** |",
                f"| Within ≤50 m / ≤250 m / ≤1 km / ≤2.5 km | {full_10k_res['within_50']:.1f}% / {full_10k_res['within_250']:.1f}% / {full_10k_res['within_1k']:.1f}% / {full_10k_res['within_2500']:.1f}% |",
                f"| Median / P75 / P90 / P95 error | {fmt_dist(full_10k_res['p50_m'])} / {fmt_dist(full_10k_res['p75_m'])} / {fmt_dist(full_10k_res['p90_m'])} / {fmt_dist(full_10k_res['p95_m'])} |",
                f"| Parallel wall time & throughput | {full_10k_res['elapsed_s']:.1f} s ({full_10k_res['qps']:.1f} QPS across all cores) |",
                "",
            ]
        )

    lines.extend(
        [
            "## Reproduction",
            "",
            "```bash",
            shlex.join(["python3", "scripts/bench_messy_streets.py", "--db",
                        str(args.db.relative_to(ROOT) if args.db.is_relative_to(ROOT) else args.db),
                        "--report", str(args.report.relative_to(ROOT) if args.report.is_relative_to(ROOT) else args.report),
                        "--threads", str(args.threads)]),
            "```",
            "",
            "## Citation & Data Attribution",
            "",
            "> Edward Gaere and Florian von Wangenheim. 2026. *MESSY STREETS: A Benchmark for Geocoding Real-World Addresses.* Proceedings of the 34th ACM International Conference on Advances in Geographic Information Systems (SIGSPATIAL '26), `https://doi.org/10.1145/3841645.3843362`.",
            "",
            "Benchmark records originate from the 2024 Web Data Commons corpus verified against OpenStreetMap (© OpenStreetMap contributors, ODbL 1.0) and OpenAddresses (see `EdGaere/MessyStreets/artifact/LICENSE-DATA`).",
            "",
        ]
    )

    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text("\n".join(lines), encoding="utf-8")
    record_success()
    print(f"\n[messy-streets] wrote report -> {args.report}", flush=True)


if __name__ == "__main__":
    main()
