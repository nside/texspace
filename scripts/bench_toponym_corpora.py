#!/usr/bin/env python3
"""
ACL 2018 Toponym Resolution Corpora Benchmark (`LGL`, `GeoVirus`, `TR-News`, `WikToR`).

Source: https://github.com/milangritta/Pragmatic-Guide-to-Geoparsing-Evaluation
(Gritta et al., ACL 2018 / LREC 2020 — cached under gitignored `eval/cache/toponym_corpora/`).

Note: Evaluates isolated context-free gazetteer resolution of each annotated toponym mention
without article prose context.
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
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run

BASE_URL = "https://raw.githubusercontent.com/milangritta/Pragmatic-Guide-to-Geoparsing-Evaluation/master/data/Corpora"
CORPORA = [
    ("LGL", "lgl.xml"),
    ("GeoVirus", "GeoVirus.xml"),
    ("TR-News", "TR-News.xml"),
    ("WikToR", "WikToR.xml"),
]
MAX_EARTH_KM = 20_039.0
LOG_MAX_EARTH = math.log1p(MAX_EARTH_KM)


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


def ensure_corpus(cache_dir: Path, filename: str) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    path = cache_dir / filename
    if not path.is_file():
        url = f"{BASE_URL}/{filename}"
        print(f"[toponym-corpora] downloading {url} -> {path} ...", flush=True)
        urllib.request.urlretrieve(url, str(path))
    return path


def parse_float(raw: str | None) -> float | None:
    if not raw:
        return None
    try:
        v = float(raw.strip())
    except ValueError:
        return None
    return v if math.isfinite(v) else None


def parse_corpus(label: str, path: Path) -> list[dict[str, Any]]:
    root = ET.fromstring(path.read_bytes())
    rows: list[dict[str, Any]] = []
    if label in ("LGL", "TR-News"):
        for node in root.findall(".//toponym"):
            lat = parse_float(node.findtext(".//lat"))
            lon = parse_float(node.findtext(".//lon"))
            query = (node.findtext("phrase") or node.findtext("name") or "").strip()
            if query and lat is not None and lon is not None:
                rows.append({"query": query, "lat": lat, "lon": lon})
    elif label == "GeoVirus":
        for node in root.findall(".//location"):
            lat = parse_float(node.findtext("lat"))
            lon = parse_float(node.findtext("lon"))
            query = (node.findtext("name") or "").strip()
            if query and lat is not None and lon is not None:
                rows.append({"query": query, "lat": lat, "lon": lon})
    elif label == "WikToR":
        for page in root:
            lat = parse_float(page.findtext("lat"))
            lon = parse_float(page.findtext("lon"))
            query = (page.findtext("toponymName") or "").strip()
            if query and lat is not None and lon is not None:
                rows.append({"query": query, "lat": lat, "lon": lon})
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


def score_corpus(rows: list[dict[str, Any]], preds: dict[str, dict]) -> dict[str, Any]:
    n = len(rows)
    found = 0
    acc25 = 0
    acc161 = 0
    errs: list[float] = []
    auc_sum = 0.0
    for r in rows:
        rec = preds.get(r["query"]) or {}
        results = rec.get("results") or []
        if not results:
            auc_sum += 1.0
            continue
        found += 1
        top = results[0]
        d_km = haversine_km(float(top["lat"]), float(top["lon"]), r["lat"], r["lon"])
        errs.append(d_km)
        if d_km <= 25.0:
            acc25 += 1
        if d_km <= 161.0:
            acc161 += 1
        auc_sum += min(1.0, math.log1p(d_km) / LOG_MAX_EARTH)
    return {
        "n": n,
        "crr": pct(found, n),
        "acc25": pct(acc25, n),
        "acc161": pct(acc161, n),
        "median_km": fmt_km(percentile(errs, 0.50)),
        "auc": f"{(auc_sum / n):.3f}" if n > 0 else "n/a",
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Evaluate texspace TXG v4 on LGL, GeoVirus, TR-News, and WikToR.")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--threads", type=int, default=0)
    ap.add_argument("--cache-dir", type=Path, default=Path("eval/cache/toponym_corpora"))
    ap.add_argument("--report", type=Path, default=Path("eval/toponym_corpora_report.md"))
    args = ap.parse_args()

    finish_evidence = start_run(args.report, args.txg_db, args.bin)
    datasets: list[tuple[str, list[dict[str, Any]]]] = []
    unique_queries: set[str] = set()
    for label, fn in CORPORA:
        path = ensure_corpus(args.cache_dir, fn)
        rows = parse_corpus(label, path)
        datasets.append((label, rows))
        for r in rows:
            unique_queries.add(r["query"])

    q_list = sorted(unique_queries)
    preds, elapsed = run_batch(args.bin, args.txg_db, q_list, args.threads)

    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    lines = [
        "# ACL 2018 Toponym Resolution Corpora Report (`LGL`, `GeoVirus`, `TR-News`, `WikToR`)",
        "",
        f"- **Updated:** {now}",
        "- **Source:** Gritta et al. (`milangritta/Pragmatic-Guide-to-Geoparsing-Evaluation`, ACL 2018)",
        f"- **TXG Archive:** `{args.txg_db}`",
        f"- **Evaluation mode:** Isolated context-free gazetteer lookup (no article prose context) via `texspace batch --limit 1 --compact` ({len(q_list)} unique toponyms in {elapsed:.1f}s)",
        "",
        "## 1. Per-Corpus Toponym Resolution",
        "",
        "| Corpus | Toponyms | CRR | Acc@25km | Acc@161km | Median Err | AUC (↓) |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for label, rows in datasets:
        st = score_corpus(rows, preds)
        lines.append(
            f"| `{label}` | {st['n']} | {st['crr']} | {st['acc25']} | {st['acc161']} | {st['median_km']} | {st['auc']} |"
        )
        print(f"  {label:10s}: n={st['n']:4d} CRR={st['crr']} Acc@25km={st['acc25']} Acc@161km={st['acc161']} med={st['median_km']} AUC={st['auc']}")
    lines.append("")

    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text("\n".join(lines), encoding="utf-8")
    finish_evidence()
    print(f"Wrote {args.report} ({len(q_list)} unique queries, {elapsed:.1f}s)")


if __name__ == "__main__":
    main()
