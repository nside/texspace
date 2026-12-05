#!/usr/bin/env python3
"""
Unified Competitor Eval Scorecard Generator (`eval/COMPETITOR_SCORECARD.md`).

Aggregates all texspace benchmark reports across addresses, non-addresses, web addresses
(MESSY STREETS), reverse geocoding, autocomplete, nearby/directional search, and sidecars
into a single side-by-side competitive tracking scorecard.
"""

from __future__ import annotations

import argparse
import datetime as dt
import re
from pathlib import Path


def parse_md_table(text: str, heading_substr: str) -> list[dict[str, str]]:
    """Parse the first Markdown table appearing after `heading_substr`."""
    idx = text.find(heading_substr)
    if idx == -1:
        return []
    lines = text[idx:].splitlines()
    tbl_lines: list[str] = []
    in_tbl = False
    for line in lines[1:]:
        s = line.strip()
        if s.startswith("|") and s.endswith("|"):
            tbl_lines.append(s)
            in_tbl = True
        elif in_tbl:
            break
    if len(tbl_lines) < 3:
        return []
    headers = [c.strip() for c in tbl_lines[0].strip("|").split("|")]
    rows: list[dict[str, str]] = []
    for row_line in tbl_lines[2:]:
        cells = [c.strip() for c in row_line.strip("|").split("|")]
        if len(cells) == len(headers):
            rows.append(dict(zip(headers, cells)))
    return rows


def clean(s: str) -> str:
    return re.sub(r"\*+", "", s or "").strip()


def first_pct(s: str) -> str:
    m = re.search(r"\d+\.\d+%", s or "")
    return m.group(0) if m else clean(s) or "—"


def canonical_engine(raw: str) -> str:
    k = clean(raw).lower()
    if k.startswith("texspace txg") or k in ("texspace_txg", "txg_v2"):
        return "texspace_txg"
    if k.startswith("texspace") or k == "sqlite":
        return "texspace"
    if "google" in k:
        return "google"
    if "arcgis" in k:
        return "arcgis"
    if "mapbox" in k:
        return "mapbox"
    if "pelias" in k:
        return "pelias"
    if "photon" in k:
        return "photon"
    if "nominatim" in k:
        return "nominatim"
    if "here" in k:
        return "here"
    return k


def extract_provider_col(rows: list[dict[str, str]], key_col: str, val_col: str, pct_only: bool = True) -> dict[str, str]:
    out: dict[str, str] = {}
    for r in rows:
        eng = canonical_engine(r.get(key_col, ""))
        val = r.get(val_col, "")
        out[eng] = first_pct(val) if pct_only else clean(val)
    return out


def main() -> None:
    ap = argparse.ArgumentParser(description="Generate unified eval/COMPETITOR_SCORECARD.md from eval reports")
    ap.add_argument("--eval-dir", type=Path, default=Path("eval"))
    ap.add_argument("--out", type=Path, default=Path("eval/COMPETITOR_SCORECARD.md"))
    args = ap.parse_args()

    ed = args.eval_dir
    def read_opt(name: str) -> str:
        p = ed / name
        return p.read_text(encoding="utf-8") if p.is_file() else ""

    tp_addr = read_opt("third_party_global_holdout_report.md")
    g_blind = read_opt("global_blind_holdout_report.md")
    tp_na = read_opt("third_party_non_address_holdout_report.md")
    messy_sq = read_opt("messy_streets_report.md")
    messy_tx = read_opt("txg_messy_streets_report.md")
    rev_ac = read_opt("global_reverse_autocomplete_report.md")
    nearby = read_opt("nearby_report.md")
    local_foc = read_opt("local_focus_report.md")
    enrich = read_opt("enrich_sidecars_report.md")

    # Extract metrics per engine
    m_tp_addr = extract_provider_col(parse_md_table(tp_addr, "## Overall Summary"), "Provider", "Top-1 Pass (95% CI)")
    m_g_blind = extract_provider_col(parse_md_table(g_blind, "## Overall Summary"), "Provider", "Top-1 Pass (95% CI)")
    m_g_fpr = extract_provider_col(parse_md_table(g_blind, "## Negative / Unmatchable Slice"), "Provider", "Hallucination FPR (↓)")
    m_tp_na = extract_provider_col(parse_md_table(tp_na, "## Overall Summary"), "Provider", "Top-1 Pass (95% CI)")
    m_na_fpr = extract_provider_col(parse_md_table(tp_na, "## Negative / Unmatchable Slice"), "Provider", "Hallucination FPR (↓)")

    # Per-slice non-address breakdown
    na_slice_rows = parse_md_table(tp_na, "## Per-Slice Top-1 Accuracy")
    na_slices: dict[str, dict[str, str]] = {}
    for r in na_slice_rows:
        sl = clean(r.get("Slice", "")).strip("`")
        na_slices[sl] = {}
        for k, v in r.items():
            if k.endswith("Top-1"):
                eng = canonical_engine(k.replace("Top-1", "").strip())
                na_slices[sl][eng] = first_pct(v)

    # MESSY STREETS Table 4 GH6
    m_messy: dict[str, str] = {}
    for r in parse_md_table(messy_sq, "## Paper Table 4"):
        eng = canonical_engine(r.get("Geocoder", ""))
        m_messy[eng] = first_pct(r.get("GH6 (±0.6 km)", ""))
    for r in parse_md_table(messy_tx, "## Paper Table 4"):
        eng = canonical_engine(r.get("Geocoder", ""))
        if eng in ("texspace", "texspace_txg"):
            m_messy["texspace_txg"] = first_pct(r.get("GH6 (±0.6 km)", ""))

    # Reverse & Autocomplete
    m_rev_150 = extract_provider_col(parse_md_table(rev_ac, "## 1. Global Reverse Geocoding"), "Engine", "Top-1 ≤150m")
    m_rev_med = extract_provider_col(parse_md_table(rev_ac, "## 1. Global Reverse Geocoding"), "Engine", "Median Err", pct_only=False)
    m_ac_foc8 = extract_provider_col(parse_md_table(rev_ac, "### Focus-Biased"), "Engine", "8 chars (Addr/NA)")
    m_ac_foc12 = extract_provider_col(parse_md_table(rev_ac, "### Focus-Biased"), "Engine", "12 chars (Addr/NA)")
    m_ac_unf12 = extract_provider_col(parse_md_table(rev_ac, "### Unfocused"), "Engine", "12 chars (Addr/NA)")

    # Nearby & Viewport-Focused Local Geocoding
    m_nb_rad = extract_provider_col(parse_md_table(nearby, "## Summary"), "Engine", "Radius Invariant")
    m_nb_cat = extract_provider_col(parse_md_table(nearby, "## Summary"), "Engine", "Category Precision")
    m_nb_rec = extract_provider_col(parse_md_table(nearby, "## Summary"), "Engine", "Third-Party Recall@15")
    m_loc_t1 = extract_provider_col(parse_md_table(local_foc, "## 1. Overall Viewport-Focused"), "Engine", "Top-1 Pass")
    m_loc_st = extract_provider_col(parse_md_table(local_foc, "## 1. Overall Viewport-Focused"), "Engine", "Streets (30)")
    m_loc_hm = extract_provider_col(parse_md_table(local_foc, "## 1. Overall Viewport-Focused"), "Engine", "Homonyms (30)")
    m_loc_ch = extract_provider_col(parse_md_table(local_foc, "## 1. Overall Viewport-Focused"), "Engine", "Chains (24)")

    engines = [
        ("texspace", "**texspace (SQLite)**"),
        ("texspace_txg", "**texspace (TXG v2)**"),
        ("google", "Google Maps"),
        ("arcgis", "ArcGIS World"),
        ("here", "HERE v7"),
        ("mapbox", "Mapbox v6"),
        ("pelias", "Pelias (Geocode.earth)"),
        ("photon", "Photon (OSM)"),
    ]

    def row_line(label: str, mapping: dict[str, str], source_ref: str) -> str:
        cells = [mapping.get(k, "—") for k, _ in engines]
        return f"| {label} | " + " | ".join(cells) + f" | {source_ref} |"

    now_str = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    lines = [
        "# Texspace Unified Competitor Evaluation Scorecard",
        "",
        f"- **Updated:** {now_str}",
        "- **Engines tracked:** `texspace` (SQLite), `texspace_txg` (Serverless TXG v2), `google`, `arcgis`, `here`, `mapbox`, `pelias`, `photon` (+ 12 published MESSY STREETS baselines)",
        "- **Cost:** `texspace` & `texspace_txg` = `$0` self-hosted / static CDN vs `$40–$5,000 / 1M` commercial APIs",
        "",
        "## Cross-Suite Head-to-Head Matrix",
        "",
        "| Benchmark / Metric | " + " | ".join(lbl for _, lbl in engines) + " | Report |",
        "|---|" + "---:|" * len(engines) + "---|",
        row_line("**Third-Party Global Addresses** (440, Top-1)", m_tp_addr, "[third_party_global_holdout_report.md](third_party_global_holdout_report.md)"),
        row_line("**Global Blind Holdout** (440 mixed, Top-1)", m_g_blind, "[global_blind_holdout_report.md](global_blind_holdout_report.md)"),
        row_line("↳ Global Blind Unmatchable FPR (↓)", m_g_fpr, "[global_blind_holdout_report.md](global_blind_holdout_report.md)"),
        row_line("**MESSY STREETS Gold** (1,000 web, GH6 ±0.6km)", m_messy, "[messy_streets_report.md](messy_streets_report.md)"),
        row_line("**Third-Party Non-Address Holdout** (319, Top-1)", m_tp_na, "[third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md)"),
        row_line("↳ Non-Address Unmatchable FPR (↓)", m_na_fpr, "[third_party_non_address_holdout_report.md](third_party_non_address_holdout_report.md)"),
        row_line("**Global Reverse Geocoding** (120 pts, ≤150m)", m_rev_150, "[global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md)"),
        row_line("↳ Global Reverse Median Error (↓)", m_rev_med, "[global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md)"),
        row_line("**Focused Autocomplete** (8 chars, Top-5)", m_ac_foc8, "[global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md)"),
        row_line("**Focused Autocomplete** (12 chars, Top-5)", m_ac_foc12, "[global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md)"),
        row_line("**Unfocused Autocomplete** (12 chars, Top-5)", m_ac_unf12, "[global_reverse_autocomplete_report.md](global_reverse_autocomplete_report.md)"),
        row_line("**Nearby Search** — Radius Invariant (18 cases)", m_nb_rad, "[nearby_report.md](nearby_report.md)"),
        row_line("**Nearby Search** — Category Precision", m_nb_cat, "[nearby_report.md](nearby_report.md)"),
        row_line("**Nearby Search** — Third-Party Recall@15", m_nb_rec, "[nearby_report.md](nearby_report.md)"),
        row_line("**Viewport-Focused Local Geocoding** (84, Top-1)", m_loc_t1, "[local_focus_report.md](local_focus_report.md)"),
        row_line("↳ Ambiguous Streets / Homonyms / Chains", {k: f"{m_loc_st.get(k,'—')} / {m_loc_hm.get(k,'—')} / {m_loc_ch.get(k,'—')}" for k, _ in engines}, "[local_focus_report.md](local_focus_report.md)"),
        "",
        "## Non-Address Holdout Per-Slice Breakdown (319 Queries)",
        "",
        "| Slice | " + " | ".join(lbl for _, lbl in engines) + " |",
        "|---|" + "---:|" * len(engines),
    ]
    for sl in sorted(na_slices.keys()):
        cells = [na_slices[sl].get(k, "—") for k, _ in engines]
        lines.append(f"| `{sl}` | " + " | ".join(cells) + " |")

    lines += [
        "",
        "## Offline Sidecars & Serverless `enrich` (Texspace-Native)",
        "",
    ]
    for row in parse_md_table(enrich, "## 1. IANA Timezone") + parse_md_table(enrich, "## 2. Serverless"):
        lines.append(f"- **{clean(row.get('Metric', ''))}:** {clean(row.get('Result', ''))}")

    lines += [
        "",
        "## Re-run Scorecard",
        "",
        "```bash",
        "python3 scripts/eval_scorecard.py",
        "```",
        "",
    ]

    args.out.write_text("\n".join(lines), encoding="utf-8")
    print(f"Wrote unified scorecard -> {args.out}")


if __name__ == "__main__":
    main()
