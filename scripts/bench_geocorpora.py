#!/usr/bin/env python3
"""
GeoCorpora Third-Party Toponym Resolution Benchmark (`texspace_txg`, MIT).

Dataset: Wallgrün et al. (2018), GeoCorpora: Building a Corpus to Test and Train Microblog
Geoparsers, IJGIS (doi:10.1080/13658816.2017.1368523).
Source: https://github.com/geovista/GeoCorpora (MIT License).

Strict holdout hygiene:
  - Raw TSV is cached under gitignored `eval/cache/geocorpora/`.
  - All surface strings are evaluated verbatim via `texspace batch --limit 1 --compact`
    with zero preprocessing or query inspection.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import subprocess
import tempfile
import time
import urllib.request
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run

DATA_URL = "https://raw.githubusercontent.com/geovista/GeoCorpora/master/geocorpora_1544784178012.tsv"
DATA_FILENAME = "geocorpora_1544784178012.tsv"


def haversine_km(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return float("nan")
    s = sorted(vals)
    idx = (len(s) - 1) * p
    lo = int(math.floor(idx))
    hi = min(len(s) - 1, lo + 1)
    return s[lo] * (1.0 - (idx - lo)) + s[hi] * (idx - lo)


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def fmt_km(km: float) -> str:
    if math.isnan(km):
        return "n/a"
    return f"{km:.2f} km" if km >= 1.0 else f"{km * 1000.0:.0f} m"


def ensure_dataset(cache_dir: Path) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    path = cache_dir / DATA_FILENAME
    if not path.is_file():
        print(f"[geocorpora] downloading {DATA_URL} -> {path} ...", flush=True)
        urllib.request.urlretrieve(DATA_URL, str(path))
    return path


def load_mentions(tsv_path: Path) -> list[dict[str, Any]]:
    lines = tsv_path.read_text(encoding="utf-8", errors="ignore").splitlines()
    if not lines:
        return []
    hdr = lines[0].split("\t")
    i_txt = hdr.index("text")
    i_top = hdr.index("toponym")
    i_lon = hdr.index("longitude")
    i_lat = hdr.index("latitude")

    rows: list[dict[str, Any]] = []
    for ln in lines[1:]:
        cols = ln.split("\t")
        if len(cols) <= max(i_txt, i_top, i_lon, i_lat):
            continue
        text = cols[i_txt].strip()
        toponym = cols[i_top].strip()
        raw_lat = cols[i_lat].strip()
        raw_lon = cols[i_lon].strip()
        if not text or not raw_lat or not raw_lon:
            continue
        try:
            lat = float(raw_lat)
            lon = float(raw_lon)
        except ValueError:
            continue
        is_non_canonical = bool(toponym) and text.lower() != toponym.lower()
        stripped = text.replace(".", "")
        is_short_abbrev = len(text) <= 4 and stripped.isascii() and stripped.isalpha()
        rows.append(
            {
                "text": text,
                "lat": lat,
                "lon": lon,
                "non_canonical": is_non_canonical,
                "short_abbrev": is_short_abbrev,
                "uniq_key": (text.lower(), round(lat, 2), round(lon, 2)),
            }
        )
    return rows


def run_batch(bin_path: Path, txg_db: Path, queries: list[str], threads: int) -> tuple[dict[str, dict], float]:
    with tempfile.NamedTemporaryFile("w", suffix=".ndjson", encoding="utf-8", delete=False) as fin:
        in_path = Path(fin.name)
        for idx, q in enumerate(queries):
            fin.write(json.dumps({"id": str(idx), "query": q}, ensure_ascii=False) + "\n")
    out_path = in_path.with_suffix(".out.ndjson")
    t0 = time.perf_counter()
    try:
        subprocess.run(
            [
                str(bin_path),
                "batch",
                "--db",
                str(txg_db),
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
                preds[queries[int(rec["id"])]] = rec
        return preds, elapsed
    finally:
        in_path.unlink(missing_ok=True)
        out_path.unlink(missing_ok=True)


def score_slice(rows: list[dict[str, Any]], preds: dict[str, dict]) -> dict[str, Any]:
    n = len(rows)
    found = 0
    acc25 = 0
    acc161 = 0
    errs: list[float] = []
    for r in rows:
        rec = preds.get(r["text"]) or {}
        results = rec.get("results") or []
        if not results:
            continue
        found += 1
        top = results[0]
        d_km = haversine_km(float(top["lat"]), float(top["lon"]), r["lat"], r["lon"])
        errs.append(d_km)
        if d_km <= 25.0:
            acc25 += 1
        if d_km <= 161.0:
            acc161 += 1
    return {
        "n": n,
        "crr": pct(found, n),
        "acc25": pct(acc25, n),
        "acc161": pct(acc161, n),
        "median_km": fmt_km(percentile(errs, 0.50)),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Evaluate texspace TXG v4 on GeoCorpora (MIT).")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--threads", type=int, default=0)
    ap.add_argument("--cache-dir", type=Path, default=Path("eval/cache/geocorpora"))
    ap.add_argument("--report", type=Path, default=Path("eval/geocorpora_report.md"))
    args = ap.parse_args()

    finish_evidence = start_run(args.report, args.txg_db, args.bin)
    tsv_path = ensure_dataset(args.cache_dir)
    rows = load_mentions(tsv_path)
    unique_texts = sorted({r["text"] for r in rows})
    preds, elapsed = run_batch(args.bin, args.txg_db, unique_texts, args.threads)

    seen_uniq: set[tuple[str, float, float]] = set()
    uniq_rows: list[dict[str, Any]] = []
    for r in rows:
        if r["uniq_key"] not in seen_uniq:
            seen_uniq.add(r["uniq_key"])
            uniq_rows.append(r)

    slices = [
        ("all_mentions", rows),
        ("non_canonical", [r for r in rows if r["non_canonical"]]),
        ("short_abbrev_le4", [r for r in rows if r["short_abbrev"]]),
        ("unique_mentions", uniq_rows),
    ]
    results = [(name, score_slice(srows, preds)) for name, srows in slices]

    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    lines = [
        "# GeoCorpora Third-Party Toponym Resolution Report",
        "",
        f"- **Updated:** {now}",
        "- **Dataset:** Penn State GeoVISTA GeoCorpora (`geocorpora_1544784178012.tsv`, MIT, Wallgrün et al. IJGIS 2018)",
        f"- **TXG Archive:** `{args.txg_db}`",
        f"- **Evaluation mode:** Verbatim isolated surface strings via `texspace batch --limit 1 --compact` ({len(unique_texts)} unique strings in {elapsed:.1f}s)",
        "",
        "## 1. GeoCorpora Toponym Resolution Summary",
        "",
        "| Slice | Mentions | CRR | Acc@25km | Acc@161km | Median Err |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    for name, st in results:
        lines.append(
            f"| `{name}` | {st['n']} | {st['crr']} | {st['acc25']} | {st['acc161']} | {st['median_km']} |"
        )
    lines.append("")

    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text("\n".join(lines), encoding="utf-8")
    finish_evidence()
    print(f"Wrote {args.report} ({len(rows)} mentions, {len(unique_texts)} unique queries, {elapsed:.1f}s)")
    for name, st in results:
        print(f"  {name:18s}: n={st['n']:4d} CRR={st['crr']} Acc@25km={st['acc25']} Acc@161km={st['acc161']} med={st['median_km']}")


if __name__ == "__main__":
    main()
