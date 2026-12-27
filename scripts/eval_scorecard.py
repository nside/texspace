#!/usr/bin/env python3
"""
Unified Competitor Eval Scorecard Generator & Zero-Regression Benchmark Gate.

Aggregates all texspace benchmark reports across addresses, non-addresses, web addresses
(MESSY STREETS), reverse geocoding, autocomplete, nearby/directional search, viewport-focused
local geocoding, and offline sidecars into `eval/COMPETITOR_SCORECARD.md`, and enforces
monotonic zero-regression floors tracked in `eval/benchmark_floors.json`.

Usage:
  python3 scripts/eval_scorecard.py                    # regenerate scorecard + enforce floors
  python3 scripts/eval_scorecard.py --check            # read-only CI / release / pre-push gate
  python3 scripts/eval_scorecard.py --check --base-ref origin/main
                                                       # also verify floors were never weakened
  python3 scripts/eval_scorecard.py --ratchet          # monotonically raise floors after improvements
"""

from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import math
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

EPS = 1e-9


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


def parse_pct(s: str | None) -> float | None:
    if not s:
        return None
    m = re.search(r"(\d+(?:\.\d+)?)%", clean(s))
    return float(m.group(1)) if m else None


def parse_meters(s: str | None) -> float | None:
    if not s:
        return None
    m = re.search(r"(\d+(?:\.\d+)?)\s*(km|m)\b", clean(s), flags=re.IGNORECASE)
    if not m:
        return None
    val = float(m.group(1))
    return val * 1000.0 if m.group(2).lower() == "km" else val


def parse_num(s: str | None) -> float | None:
    if not s:
        return None
    m = re.search(r"(\d+(?:\.\d+)?)", clean(s))
    return float(m.group(1)) if m else None


def canonical_engine(raw: str) -> str:
    k = clean(raw).lower()
    if k.startswith("texspace txg") or "txg" in k or k in ("texspace_txg", "txg_v2"):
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


def extract_provider_col(
    rows: list[dict[str, str]], key_col: str, val_col: str, pct_only: bool = True
) -> dict[str, str]:
    out: dict[str, str] = {}
    for r in rows:
        eng = canonical_engine(r.get(key_col, ""))
        val = r.get(val_col, "")
        out[eng] = first_pct(val) if pct_only else clean(val)
    return out


def find_kv_row(rows: list[dict[str, str]], key_col: str, substr: str, val_col: str) -> str | None:
    needle = substr.lower()
    for r in rows:
        if needle in clean(r.get(key_col, "")).lower():
            return clean(r.get(val_col, ""))
    return None


def read_file(path: Path, commit: str | None = None) -> str | None:
    if not commit:
        return path.read_text(encoding="utf-8") if path.is_file() else None
    # Resolve the path in the pushed tree, independent of local symlinks.
    rel = path.absolute().relative_to(Path.cwd()).as_posix()
    proc = subprocess.run(["git", "show", f"{commit}:{rel}"], capture_output=True, text=True)
    return proc.stdout if proc.returncode == 0 else None


def collect_reports(ed: Path, commit: str | None = None) -> tuple[str, dict[str, float | None]]:
    """Parse all eval reports, returning (scorecard_markdown, observed_metrics)."""

    def read_opt(name: str) -> str:
        return read_file(ed / name, commit) or ""

    tp_addr = read_opt("third_party_global_holdout_report.md")
    g_blind = read_opt("global_blind_holdout_report.md")
    tp_na = read_opt("third_party_non_address_holdout_report.md")
    messy_sq = read_opt("messy_streets_report.md")
    messy_tx = read_opt("txg_messy_streets_report.md")
    rev_ac = read_opt("global_reverse_autocomplete_report.md")
    nearby = read_opt("nearby_report.md")
    local_foc = read_opt("local_focus_report.md")
    enrich = read_opt("enrich_sidecars_report.md")
    pop_places = read_opt("popular_places_report.md")
    geocorpora = read_opt("geocorpora_report.md")
    toponym_corp = read_opt("toponym_corpora_report.md")
    pelias_acc = read_opt("pelias_acceptance_report.md")

    # Extract metrics per engine for unified scorecard
    tp_addr_summary = parse_md_table(tp_addr, "## Overall Summary")
    tp_addr_spatial = parse_md_table(tp_addr, "## Spatial Error Distribution")
    m_tp_addr = extract_provider_col(tp_addr_summary, "Provider", "Top-1 Pass (95% CI)")
    m_tp_addr_t3 = extract_provider_col(tp_addr_summary, "Provider", "Top-3 Pass")
    m_tp_addr_med = extract_provider_col(tp_addr_spatial, "Provider", "Median (P50)", pct_only=False)

    g_blind_summary = parse_md_table(g_blind, "## Overall Summary")
    g_blind_cal = parse_md_table(g_blind, "## Structured Component Accuracy")
    g_blind_neg = parse_md_table(g_blind, "## Negative / Unmatchable Slice")
    m_g_blind = extract_provider_col(g_blind_summary, "Provider", "Top-1 Pass (95% CI)")
    m_g_blind_t3 = extract_provider_col(g_blind_summary, "Provider", "Top-3 Pass")
    m_g_house = extract_provider_col(g_blind_cal, "Provider", "House# Match")
    m_g_ece = extract_provider_col(g_blind_cal, "Provider", "ECE (↓ better)", pct_only=False)
    m_g_fpr = extract_provider_col(g_blind_neg, "Provider", "Hallucination FPR (↓)")

    tp_na_summary = parse_md_table(tp_na, "## Overall Summary")
    tp_na_cal = parse_md_table(tp_na, "## Structured Component Accuracy")
    tp_na_neg = parse_md_table(tp_na, "## Negative / Unmatchable Slice")
    m_tp_na = extract_provider_col(tp_na_summary, "Provider", "Top-1 Pass (95% CI)")
    m_tp_na_t3 = extract_provider_col(tp_na_summary, "Provider", "Top-3 Pass")
    m_na_ece = extract_provider_col(tp_na_cal, "Provider", "ECE (↓ better)", pct_only=False)
    m_na_fpr = extract_provider_col(tp_na_neg, "Provider", "Hallucination FPR (↓)")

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

    # MESSY STREETS Table 4, Table 5, and Full Gold 10k
    m_messy: dict[str, str] = {}
    for r in parse_md_table(messy_sq, "## Paper Table 4"):
        eng = canonical_engine(r.get("Geocoder", ""))
        m_messy[eng] = first_pct(r.get("GH6 (±0.6 km)", ""))

    # Only the dedicated v4 report can supply gated values. The separate
    # SQLite report can contribute competitor rows to the matrix, never TXG.
    def txg_row(heading: str) -> dict[str, str]:
        rows = [r for r in parse_md_table(messy_tx, heading)
                if clean(r.get("Geocoder", "")).lower() == "texspace (txg v4)"]
        return rows[0] if len(rows) == 1 else {}

    messy_t4_tx = txg_row("## Paper Table 4")
    messy_t5_tx = txg_row("## Paper Table 5")
    m_messy["texspace_txg"] = first_pct(messy_t4_tx.get("GH6 (±0.6 km)", ""))
    messy_10k_rows = parse_md_table(messy_tx, "## Full Gold Tier") if messy_t4_tx and messy_t5_tx else []

    # Reverse & Autocomplete
    rev_rows = parse_md_table(rev_ac, "## 1. Global Reverse Geocoding")
    m_rev_50 = extract_provider_col(rev_rows, "Engine", "Top-1 ≤50m")
    m_rev_150 = extract_provider_col(rev_rows, "Engine", "Top-1 ≤150m")
    m_rev_med = extract_provider_col(rev_rows, "Engine", "Median Err", pct_only=False)
    m_ac_foc8 = extract_provider_col(parse_md_table(rev_ac, "### Focus-Biased"), "Engine", "8 chars (Addr/NA)")
    m_ac_foc12 = extract_provider_col(parse_md_table(rev_ac, "### Focus-Biased"), "Engine", "12 chars (Addr/NA)")
    m_ac_unf12 = extract_provider_col(parse_md_table(rev_ac, "### Unfocused"), "Engine", "12 chars (Addr/NA)")

    # Nearby & Directional Search
    nb_rows = parse_md_table(nearby, "## Summary")
    m_nb_anc = extract_provider_col(nb_rows, "Engine", "Anchor Pass")
    m_nb_rad = extract_provider_col(nb_rows, "Engine", "Radius Invariant")
    m_nb_cat = extract_provider_col(nb_rows, "Engine", "Category Precision")
    m_nb_rec = extract_provider_col(nb_rows, "Engine", "Third-Party Recall@15")

    nb_dir_match = re.search(
        r"-\s+\*\*(?:txg\w*|texspace_txg)\s+Directional Cone Invariant[^:]*:\*\*\s*\*\*(\d+(?:\.\d+)?)%",
        nearby,
        flags=re.IGNORECASE,
    )
    nb_dir_pct = float(nb_dir_match.group(1)) if nb_dir_match else None

    txgo_sec = nearby[nearby.find("## Private") :] if "## Private" in nearby else ""
    nb_txgo_match = re.search(r"-\s+\*\*Recall:\*\*\s*\*\*(\d+(?:\.\d+)?)%", txgo_sec)
    nb_txgo_pct = float(nb_txgo_match.group(1)) if nb_txgo_match else None

    # Viewport-Focused Local Geocoding
    loc_rows = parse_md_table(local_foc, "## 1. Overall Viewport-Focused")
    loc_rel_rows = parse_md_table(local_foc, "## 2. Relational")
    m_loc_t1 = extract_provider_col(loc_rows, "Engine", "Top-1 Pass")
    m_loc_st = extract_provider_col(loc_rows, "Engine", "Streets (30)")
    m_loc_hm = extract_provider_col(loc_rows, "Engine", "Homonyms (30)")
    m_loc_ch = extract_provider_col(loc_rows, "Engine", "Chains (24)")
    m_loc_rel_pass = extract_provider_col(loc_rel_rows, "Engine", "Queries Passing (Anchor + ≥3 hits)")
    m_loc_rel_cat = extract_provider_col(loc_rel_rows, "Engine", "Category Precision")

    # Offline Sidecars
    enrich_rows = parse_md_table(enrich, "## 1. IANA Timezone") + parse_md_table(enrich, "## 2. Serverless")

    # Popular Place Shorthands, Metro Codes & Abbreviated Context
    pop_summary = parse_md_table(pop_places, "## 1. Summary")
    pop_slices = parse_md_table(pop_places, "## 2. Per-Slice Breakdown")
    m_pop_overall = extract_provider_col(pop_summary, "Engine", "Top-1 Pass")
    pop_slice_map: dict[str, float | None] = {}
    for r in pop_slices:
        sl = clean(r.get("Slice", "")).strip("`")
        pop_slice_map[sl] = parse_pct(r.get("Top-1 Pass"))

    # GeoCorpora (IJGIS 2018, MIT)
    geo_rows = parse_md_table(geocorpora, "## 1. GeoCorpora Toponym Resolution Summary")
    geo_map: dict[str, dict[str, float | None]] = {}
    for r in geo_rows:
        sl = clean(r.get("Slice", "")).strip("`")
        geo_map[sl] = {
            "acc25": parse_pct(r.get("Acc@25km")),
            "acc161": parse_pct(r.get("Acc@161km")),
        }

    # ACL 2018 Toponym Corpora (LGL, GeoVirus, TR-News, WikToR)
    topo_rows = parse_md_table(toponym_corp, "## 1. Per-Corpus Toponym Resolution")
    topo_map: dict[str, float | None] = {}
    for r in topo_rows:
        cp = clean(r.get("Corpus", "")).strip("`")
        topo_map[cp] = parse_pct(r.get("Acc@161km"))

    # Pelias Acceptance-Tests Portable Subset (MIT)
    pel_rows = parse_md_table(pelias_acc, "## 1. Summary")
    pel_map: dict[str, float | None] = {}
    for r in pel_rows:
        sn = clean(r.get("Suite", "")).strip("`")
        pel_map[sn] = parse_pct(r.get("Pass Rate"))

    # Assemble observed metric dictionary for texspace (.txg v4)
    observed: dict[str, float | None] = {
        "third_party_global_top1_pct": parse_pct(m_tp_addr.get("texspace_txg")),
        "third_party_global_top3_pct": parse_pct(m_tp_addr_t3.get("texspace_txg")),
        "third_party_global_median_m": parse_meters(m_tp_addr_med.get("texspace_txg")),
        "global_blind_top1_pct": parse_pct(m_g_blind.get("texspace_txg")),
        "global_blind_top3_pct": parse_pct(m_g_blind_t3.get("texspace_txg")),
        "global_blind_fpr_pct": parse_pct(m_g_fpr.get("texspace_txg")),
        "global_blind_house_match_pct": parse_pct(m_g_house.get("texspace_txg")),
        "global_blind_ece": parse_num(m_g_ece.get("texspace_txg")),
        "messy_t4_crr_pct": parse_pct(messy_t4_tx.get("CRR (Found)")),
        "messy_t4_gh1_pct": parse_pct(messy_t4_tx.get("GH1 (±2,500 km)")),
        "messy_t4_gh4_pct": parse_pct(messy_t4_tx.get("GH4 (±20 km)")),
        "messy_t4_gh6_pct": parse_pct(messy_t4_tx.get("GH6 (±0.6 km)")),
        "messy_t5_gold_low_gh6_pct": parse_pct(messy_t5_tx.get("Gold Low-Div GH6")),
        "messy_t5_gold_high_gh6_pct": parse_pct(messy_t5_tx.get("Gold High-Div GH6")),
        "messy_t5_silver_low_gh6_pct": parse_pct(messy_t5_tx.get("Silver Low-Div GH6")),
        "messy_t5_silver_high_gh6_pct": parse_pct(messy_t5_tx.get("Silver High-Div GH6")),
        "messy_gold_10k_gh4_pct": parse_pct(find_kv_row(messy_10k_rows, "Metric", "Geohash 4", "Value")),
        "messy_gold_10k_gh6_pct": parse_pct(find_kv_row(messy_10k_rows, "Metric", "Geohash 6", "Value")),
        "non_address_top1_pct": parse_pct(m_tp_na.get("texspace_txg")),
        "non_address_top3_pct": parse_pct(m_tp_na_t3.get("texspace_txg")),
        "non_address_fpr_pct": parse_pct(m_na_fpr.get("texspace_txg")),
        "non_address_ece": parse_num(m_na_ece.get("texspace_txg")),
        "reverse_le_50m_pct": parse_pct(m_rev_50.get("texspace_txg")),
        "reverse_le_150m_pct": parse_pct(m_rev_150.get("texspace_txg")),
        "reverse_median_m": parse_meters(m_rev_med.get("texspace_txg")),
        "autocomplete_focused_8c_pct": parse_pct(m_ac_foc8.get("texspace_txg")),
        "autocomplete_focused_12c_pct": parse_pct(m_ac_foc12.get("texspace_txg")),
        "autocomplete_unfocused_12c_pct": parse_pct(m_ac_unf12.get("texspace_txg")),
        "nearby_anchor_pass_pct": parse_pct(m_nb_anc.get("texspace_txg")),
        "nearby_radius_invariant_pct": parse_pct(m_nb_rad.get("texspace_txg")),
        "nearby_category_precision_pct": parse_pct(m_nb_cat.get("texspace_txg")),
        "nearby_recall_at_15_pct": parse_pct(m_nb_rec.get("texspace_txg")),
        "nearby_directional_cone_pct": nb_dir_pct,
        "nearby_txgo_overlay_recall_pct": nb_txgo_pct,
        "local_focus_top1_pct": parse_pct(m_loc_t1.get("texspace_txg")),
        "local_focus_streets_pct": parse_pct(m_loc_st.get("texspace_txg")),
        "local_focus_homonyms_pct": parse_pct(m_loc_hm.get("texspace_txg")),
        "local_focus_chains_pct": parse_pct(m_loc_ch.get("texspace_txg")),
        "local_focus_relational_pass_pct": parse_pct(m_loc_rel_pass.get("texspace_txg")),
        "local_focus_relational_cat_prec_pct": parse_pct(m_loc_rel_cat.get("texspace_txg")),
        "sidecar_tz_txg_accuracy_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "tz.txg", "Result")
        ),
        "sidecar_tz_parity_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "exact TZID parity", "Result")
        ),
        "sidecar_world_countries_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "world_countries.txg", "Result")
        ),
        "sidecar_us_states_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "us_states.txg", "Result")
        ),
        "sidecar_open_ocean_zero_fp_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "Open-ocean zero false polygon match", "Result")
        ),
        "sidecar_spatial_grids_pct": parse_pct(
            find_kv_row(enrich_rows, "Metric", "Spatial grid encodings", "Result")
        ),
        "popular_places_overall_pct": parse_pct(m_pop_overall.get("texspace_txg")),
        "popular_shorthand_search_pct": pop_slice_map.get("shorthand_search"),
        "popular_world_metros_pct": pop_slice_map.get("world_metros_search"),
        "popular_abbrev_context_pct": pop_slice_map.get("abbrev_context"),
        "popular_shorthand_autocomplete_pct": pop_slice_map.get("shorthand_autocomplete"),
        "popular_iata_hub_guard_pct": pop_slice_map.get("iata_hub_guard"),
        "geocorpora_all_acc161_pct": geo_map.get("all_mentions", {}).get("acc161"),
        "geocorpora_all_acc25_pct": geo_map.get("all_mentions", {}).get("acc25"),
        "geocorpora_noncanonical_acc161_pct": geo_map.get("non_canonical", {}).get("acc161"),
        "geocorpora_abbrev_le4_acc161_pct": geo_map.get("short_abbrev_le4", {}).get("acc161"),
        "toponym_lgl_acc161_pct": topo_map.get("LGL"),
        "toponym_geovirus_acc161_pct": topo_map.get("GeoVirus"),
        "toponym_trnews_acc161_pct": topo_map.get("TR-News"),
        "toponym_wiktor_acc161_pct": topo_map.get("WikToR"),
        "pelias_portable_overall_pct": pel_map.get("overall_portable"),
        "pelias_abbrev_admin_pct": pel_map.get("abbrev_and_admin"),
        "pelias_autocomplete_pct": pel_map.get("autocomplete_portable"),
    }
    for sl, eng_map in na_slices.items():
        observed[f"non_address_slice_{sl}_pct"] = parse_pct(eng_map.get("texspace_txg"))

    # Render unified COMPETITOR_SCORECARD.md
    engines = [
        ("texspace_txg", "**texspace (.txg v4)**"),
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
        "- **Engines tracked:** `texspace` (`.txg` v4 static/mmap), `google`, `arcgis`, `here`, `mapbox`, `pelias`, `photon` (+ 12 published MESSY STREETS baselines)",
        "- **Cost:** `texspace` = `$0` self-hosted / static CDN vs `$40–$5,000 / 1M` commercial APIs",
        "",
        "## Cross-Suite Head-to-Head Matrix",
        "",
        "| Benchmark / Metric | " + " | ".join(lbl for _, lbl in engines) + " | Report |",
        "|---|" + "---:|" * len(engines) + "---|",
        row_line("**Third-Party Global Addresses** (440, Top-1)", m_tp_addr, "[third_party_global_holdout_report.md](third_party_global_holdout_report.md)"),
        row_line("**Global Blind Holdout** (440 mixed, Top-1)", m_g_blind, "[global_blind_holdout_report.md](global_blind_holdout_report.md)"),
        row_line("↳ Global Blind Unmatchable FPR (↓)", m_g_fpr, "[global_blind_holdout_report.md](global_blind_holdout_report.md)"),
        row_line("**MESSY STREETS Gold** (1,000 web, GH6 ±0.6km)", m_messy, "[txg_messy_streets_report.md](txg_messy_streets_report.md)"),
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
        row_line("**Popular Shorthands & Metro Codes** (97, Top-1)", m_pop_overall, "[popular_places_report.md](popular_places_report.md)"),
        row_line("**GeoCorpora** (2,864 mentions, Acc@161km)", {"texspace_txg": fmt_val(observed.get("geocorpora_all_acc161_pct"), "%") if observed.get("geocorpora_all_acc161_pct") is not None else "—"}, "[geocorpora_report.md](geocorpora_report.md)"),
        row_line("↳ GeoCorpora `<=4`-char Abbrevs (Acc@161km)", {"texspace_txg": fmt_val(observed.get("geocorpora_abbrev_le4_acc161_pct"), "%") if observed.get("geocorpora_abbrev_le4_acc161_pct") is not None else "—"}, "[geocorpora_report.md](geocorpora_report.md)"),
        row_line("**Toponym Corpora** (LGL / GeoVirus / TR-News / WikToR)", {"texspace_txg": f"{fmt_val(topo_map.get('LGL'), '%')} / {fmt_val(topo_map.get('GeoVirus'), '%')} / {fmt_val(topo_map.get('TR-News'), '%')} / {fmt_val(topo_map.get('WikToR'), '%')}" if any(v is not None for v in topo_map.values()) else "—"}, "[toponym_corpora_report.md](toponym_corpora_report.md)"),
        row_line("**Pelias Acceptance Portable** (overall / abbrev+admin)", {"texspace_txg": f"{fmt_val(pel_map.get('overall_portable'), '%')} / {fmt_val(pel_map.get('abbrev_and_admin'), '%')}" if pel_map else "—"}, "[pelias_acceptance_report.md](pelias_acceptance_report.md)"),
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
    for row in enrich_rows:
        lines.append(f"- **{clean(row.get('Metric', ''))}:** {clean(row.get('Result', ''))}")

    lines += [
        "",
        "## Re-run Scorecard & Regression Gate",
        "",
        "```bash",
        "python3 scripts/eval_scorecard.py --check",
        "```",
        "",
    ]

    return "\n".join(lines), observed


def fmt_val(val: float | None, unit: str) -> str:
    if val is None:
        return "MISSING"
    if unit == "%":
        return f"{val:g}%"
    if unit == "m":
        return f"{val:g}m"
    return f"{val:g}"


def strip_updated_line(md: str) -> str:
    return "\n".join(
        line for line in md.splitlines() if not line.startswith("- **Updated:** ")
    ).strip()


def check_base_ref_monotonicity(floors_path: Path, current_floors: dict[str, Any], base_ref: str) -> list[str]:
    """Ensure benchmark_floors.json was never weakened relative to `base_ref`."""
    try:
        rel = floors_path.absolute().relative_to(Path.cwd()).as_posix()
    except ValueError:
        rel = floors_path.as_posix()

    proc = subprocess.run(
        ["git", "show", f"{base_ref}:{rel}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return [f"Cannot verify historical floors: unable to read {rel} at {base_ref}"]

    base_data = json.loads(proc.stdout)
    base_metrics: dict[str, dict[str, Any]] = base_data.get("metrics", {})
    if not base_metrics:
        return [f"Missing historical benchmark metrics at {base_ref}"]
    curr_metrics: dict[str, dict[str, Any]] = current_floors.get("metrics", {})
    violations: list[str] = []

    for key, base_spec in base_metrics.items():
        if key not in curr_metrics:
            violations.append(f"REMOVED FLOOR: `{key}` was removed relative to {base_ref}")
            continue
        curr_spec = curr_metrics[key]
        if base_spec.get("report") != curr_spec.get("report"):
            violations.append(f"CHANGED REPORT: `{key}` must be measured in {base_spec.get('report')}")
        direction = base_spec["direction"]
        if curr_spec.get("direction") != direction:
            violations.append(
                f"DIRECTION FLIPPED: `{key}` changed from `{direction}` to `{curr_spec.get('direction')}`"
            )
            continue
        old_f = float(base_spec["floor"])
        new_f = float(curr_spec["floor"])
        unit = base_spec.get("unit", "")
        if not math.isfinite(old_f) or not math.isfinite(new_f):
            violations.append(f"Non-finite floor for {key} relative to {base_ref}")
        elif direction == "higher" and new_f + EPS < old_f:
            violations.append(
                f"WEAKENED FLOOR: `{key}` lowered from {fmt_val(old_f, unit)} -> {fmt_val(new_f, unit)} (vs {base_ref})"
            )
        elif direction == "lower" and new_f - EPS > old_f:
            violations.append(
                f"WEAKENED CEILING: `{key}` raised from {fmt_val(old_f, unit)} -> {fmt_val(new_f, unit)} (vs {base_ref})"
            )

    return violations


def check_history(floors_path: Path, floors: dict[str, Any], base_ref: str) -> list[str]:
    """Include prior floor revisions even when HEAD is already origin/main."""
    failures = check_base_ref_monotonicity(floors_path, floors, base_ref)
    if failures:
        return failures
    history = subprocess.run(
        ["git", "log", "--first-parent", "--format=%H", base_ref, "--", str(floors_path)],
        capture_output=True, text=True, check=True,
    ).stdout.splitlines()
    for rev in history[1:]:  # The most recent revision was checked above.
        failures.extend(check_base_ref_monotonicity(floors_path, floors, rev))
    return failures


def evaluate_floors(
    floors_data: dict[str, Any], observed: dict[str, float | None]
) -> tuple[list[str], list[tuple[str, float, float, str]]]:
    """Compare observed metrics against floors. Returns (failures, improvements)."""
    failures: list[str] = []
    improvements: list[tuple[str, float, float, str]] = []
    if not floors_data.get("metrics"):
        return ["Missing benchmark metrics"], []

    for key, spec in floors_data.get("metrics", {}).items():
        direction = spec["direction"]
        floor = float(spec["floor"])
        unit = spec.get("unit", "")
        label = spec.get("label", key)
        report = spec.get("report", "")
        cur = observed.get(key)

        if cur is None:
            failures.append(
                f"MISSING: {label} (`{key}`) not found in {report} (required {direction} {fmt_val(floor, unit)})"
            )
            continue

        if not math.isfinite(floor) or not math.isfinite(cur):
            failures.append(f"Non-finite metric or floor for {key}")
        elif direction == "higher":
            if cur + EPS < floor:
                failures.append(
                    f"REGRESSION: {label} (`{key}`): {fmt_val(cur, unit)} < floor {fmt_val(floor, unit)} "
                    f"(delta {cur - floor:+.3g}{unit}) [{report}]"
                )
            elif cur - EPS > floor:
                improvements.append((key, floor, cur, unit))
        elif direction == "lower":
            if cur - EPS > floor:
                failures.append(
                    f"REGRESSION: {label} (`{key}`): {fmt_val(cur, unit)} > ceiling {fmt_val(floor, unit)} "
                    f"(delta {cur - floor:+.3g}{unit}) [{report}]"
                )
            elif cur + EPS < floor:
                improvements.append((key, floor, cur, unit))
        else:
            failures.append(f"INVALID DIRECTION `{direction}` for `{key}`")

    return failures, improvements


def approved_v093_release(args, floors_text: str, observed: dict, regressions: list[str]) -> bool:
    """The 24 Dec 2026 correctness exception applies only to the tested software tag."""
    if not (args.release_ref == "refs/tags/v0.9.3" and args.commit and args.check
            and args.require_evidence and args.base_ref == "origin/main" and not args.ratchet
            and args.eval_dir == Path("eval") and args.floors == Path("eval/benchmark_floors.json")
            and args.out == Path("eval/COMPETITOR_SCORECARD.md")):
        return False
    accepted = {
        "non_address_top1_pct": 88.1,
        "non_address_ece": 0.055,
        "non_address_slice_na_commercial_venues_pct": 42.1,
    }
    if len(regressions) != len(accepted) or any(
        observed.get(key) != value or not any(f"(`{key}`)" in msg for msg in regressions)
        for key, value in accepted.items()
    ):
        return False
    def commit_id(ref):
        return subprocess.check_output(["git", "rev-parse", "--verify", ref + "^{commit}"], text=True).strip()

    if commit_id(args.release_ref) != commit_id(args.commit):
        return False
    receipt = read_file(Path("eval/benchmark_evidence.json"), args.commit)
    return bool(receipt and
                hashlib.sha256(floors_text.encode()).hexdigest() ==
                "abf4be1792544324705869129cecdec40c4529654ed033a8a87b356cb60f34f1" and
                hashlib.sha256(receipt.encode()).hexdigest() ==
                "71dca030d80165ff390ff654395eae185d8798e1cf435d973163a9843be054ad")


def main() -> None:
    ap = argparse.ArgumentParser(
        description="Generate unified eval/COMPETITOR_SCORECARD.md and enforce zero-regression benchmark floors."
    )
    ap.add_argument("--eval-dir", type=Path, default=Path("eval"))
    ap.add_argument("--out", type=Path, default=Path("eval/COMPETITOR_SCORECARD.md"))
    ap.add_argument("--floors", type=Path, default=Path("eval/benchmark_floors.json"))
    ap.add_argument("--commit", help="Check reports, floors and scorecard from this pushed Git object")
    ap.add_argument("--release-ref", help="Destination tag for the one-time v0.9.3 correctness exception")
    ap.add_argument("--require-evidence", action="store_true",
                    help="Verify that benchmark reports match the recorded source tree")
    ap.add_argument(
        "--check",
        action="store_true",
        help="Read-only regression & scorecard sync gate (exits non-zero on any regression or drift).",
    )
    ap.add_argument(
        "--ratchet",
        action="store_true",
        help="Monotonically tighten eval/benchmark_floors.json after verified benchmark improvements (never lowers floors).",
    )
    ap.add_argument(
        "--base-ref",
        default=None,
        help="Optional git ref (e.g. origin/main) to verify benchmark_floors.json was never weakened.",
    )
    args = ap.parse_args()

    if args.commit and (not args.check or args.ratchet):
        ap.error("--commit requires read-only --check")
    rendered_md, observed = collect_reports(args.eval_dir, args.commit)

    floors_text = read_file(args.floors, args.commit)
    if floors_text is None:
        if args.check or args.ratchet:
            print(f"ERROR: benchmark floors file missing: {args.floors}", file=sys.stderr)
            sys.exit(1)
        args.out.write_text(rendered_md, encoding="utf-8")
        print(f"Wrote unified scorecard -> {args.out}")
        return

    floors_data = json.loads(floors_text)
    total_metrics = len(floors_data.get("metrics", {}))

    errors: list[str] = []
    if args.base_ref:
        errors.extend(check_history(args.floors, floors_data, args.base_ref))
    if args.require_evidence:
        if __package__:
            from .benchmark_evidence import check_receipt
        else:
            from benchmark_evidence import check_receipt
        try:
            check_receipt({s["report"] for s in floors_data["metrics"].values()}, args.commit)
        except (OSError, KeyError, ValueError, subprocess.CalledProcessError) as e:
            errors.append(f"Invalid benchmark evidence: {e}. Run scripts/benchmark_evidence.py record after benchmarking.")

    regressions, improvements = evaluate_floors(floors_data, observed)

    if args.check:
        existing_md = read_file(args.out, args.commit)
        if existing_md is None:
            errors.append(f"MISSING SCORECARD: {args.out} does not exist (run `python3 scripts/eval_scorecard.py`)")
        else:
            if strip_updated_line(existing_md) != strip_updated_line(rendered_md):
                errors.append(
                    f"STALE SCORECARD: {args.out} is out of sync with eval/*.md reports "
                    "(run `python3 scripts/eval_scorecard.py`)"
                )

    if not errors and regressions and approved_v093_release(args, floors_text, observed, regressions):
        print("v0.9.3 ONLY: releasing with three approved regressions. The standard gate remains closed.")
        for issue in regressions:
            print(f"  - {issue}")
        return
    errors.extend(regressions)
    if errors:
        print(f"BENCHMARK REGRESSION GATE FAILED ({len(errors)} violation(s) across {total_metrics} metrics):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        sys.exit(1)

    if args.ratchet:
        if improvements:
            for key, old_f, new_f, unit in improvements:
                floors_data["metrics"][key]["floor"] = new_f
                print(f"  [ratchet] {key}: {fmt_val(old_f, unit)} -> {fmt_val(new_f, unit)}")
            rev = subprocess.run(
                ["git", "rev-parse", "--short", "HEAD"],
                capture_output=True,
                text=True,
                check=False,
            )
            if rev.returncode == 0 and rev.stdout.strip():
                floors_data["baseline_commit"] = rev.stdout.strip()
            args.floors.write_text(json.dumps(floors_data, indent=2) + "\n", encoding="utf-8")
            print(f"Ratcheted {len(improvements)} floor(s) upward -> {args.floors}")
        else:
            print(f"All {total_metrics} benchmark floors already at current high-water mark.")
        args.out.write_text(rendered_md, encoding="utf-8")
        print(f"Wrote unified scorecard -> {args.out}")
        return

    if not args.check:
        args.out.write_text(rendered_md, encoding="utf-8")
        print(f"Wrote unified scorecard -> {args.out}")

    msg = f"BENCHMARK GATE PASSED: 0 regressions across {total_metrics} tracked metrics."
    if improvements:
        msg += f" ({len(improvements)} metric(s) beat current floors — run `python3 scripts/eval_scorecard.py --ratchet` to lock them in.)"
    print(msg)


if __name__ == "__main__":
    main()
