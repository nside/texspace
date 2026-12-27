#!/usr/bin/env python3
"""
Pelias Acceptance-Tests Portable Benchmark (`pelias/acceptance-tests`, MIT).

Downloads `pelias/acceptance-tests` into gitignored `eval/cache/pelias_acceptance/`, filters
to engine-agnostic portable cases (dropping Pelias-only `boundary.gid`, `sources`, `layers`,
`boundary.country`, `boundary.rect.*`, `boundary.circle.*`, `categories`, and `ids` filters),
and runs them verbatim against `texspace` TXG v4 (`search`, `autocomplete`, `reverse`, and
composed `search/structured`).
"""

from __future__ import annotations

import argparse
import concurrent.futures
import datetime as dt
import json
import math
import subprocess
import tempfile
import time
import unicodedata
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

if __package__:
    from .benchmark_evidence import start_run
else:
    from benchmark_evidence import start_run

ZIP_URL = "https://codeload.github.com/pelias/acceptance-tests/zip/refs/heads/master"
ZIP_NAME = "acceptance-tests.zip"

PELIAS_ONLY_IN = {
    "boundary.gid",
    "sources",
    "layers",
    "boundary.country",
    "boundary.rect.min_lat",
    "boundary.rect.max_lat",
    "boundary.rect.min_lon",
    "boundary.rect.max_lon",
    "boundary.circle.lat",
    "boundary.circle.lon",
    "boundary.circle.radius",
    "categories",
    "ids",
}
PORTABLE_PROP_KEYS = {
    "name",
    "label",
    "housenumber",
    "street",
    "postalcode",
    "neighbourhood",
    "borough",
    "locality",
    "localadmin",
    "county",
    "region",
    "region_a",
    "country",
    "country_a",
    "dependency",
    "layer",
}
ABBREV_ADMIN_TOKENS = ("abbrev", "iso2", "coarse", "city_country", "admin", "wof_", "geodisambig")

# Standard ISO 3166-1 alpha-3 -> alpha-2 mapping (all 249 territories + XK).
ISO3_TO_ISO2 = {
    "ABW": "AW", "AFG": "AF", "AGO": "AO", "AIA": "AI", "ALA": "AX", "ALB": "AL", "AND": "AD",
    "ARE": "AE", "ARG": "AR", "ARM": "AM", "ASM": "AS", "ATA": "AQ", "ATF": "TF", "ATG": "AG",
    "AUS": "AU", "AUT": "AT", "AZE": "AZ", "BDI": "BI", "BEL": "BE", "BEN": "BJ", "BES": "BQ",
    "BFA": "BF", "BGD": "BD", "BGR": "BG", "BHR": "BH", "BHS": "BS", "BIH": "BA", "BLM": "BL",
    "BLR": "BY", "BLZ": "BZ", "BMU": "BM", "BOL": "BO", "BRA": "BR", "BRB": "BB", "BRN": "BN",
    "BTN": "BT", "BVT": "BV", "BWA": "BW", "CAF": "CF", "CAN": "CA", "CCK": "CC", "CHE": "CH",
    "CHL": "CL", "CHN": "CN", "CIV": "CI", "CMR": "CM", "COD": "CD", "COG": "CG", "COK": "CK",
    "COL": "CO", "COM": "KM", "CPV": "CV", "CRI": "CR", "CUB": "CU", "CUW": "CW", "CXR": "CX",
    "CYM": "KY", "CYP": "CY", "CZE": "CZ", "DEU": "DE", "DJI": "DJ", "DMA": "DM", "DNK": "DK",
    "DOM": "DO", "DZA": "DZ", "ECU": "EC", "EGY": "EG", "ERI": "ER", "ESH": "EH", "ESP": "ES",
    "EST": "EE", "ETH": "ET", "FIN": "FI", "FJI": "FJ", "FLK": "FK", "FRA": "FR", "FRO": "FO",
    "FSM": "FM", "GAB": "GA", "GBR": "GB", "GEO": "GE", "GGY": "GG", "GHA": "GH", "GIB": "GI",
    "GIN": "GN", "GLP": "GP", "GMB": "GM", "GNB": "GW", "GNQ": "GQ", "GRC": "GR", "GRD": "GD",
    "GRL": "GL", "GTM": "GT", "GUF": "GF", "GUM": "GU", "GUY": "GY", "HKG": "HK", "HMD": "HM",
    "HND": "HN", "HRV": "HR", "HTI": "HT", "HUN": "HU", "IDN": "ID", "IMN": "IM", "IND": "IN",
    "IOT": "IO", "IRL": "IE", "IRN": "IR", "IRQ": "IQ", "ISL": "IS", "ISR": "IL", "ITA": "IT",
    "JAM": "JM", "JEY": "JE", "JOR": "JO", "JPN": "JP", "KAZ": "KZ", "KEN": "KE", "KGZ": "KG",
    "KHM": "KH", "KIR": "KI", "KNA": "KN", "KOR": "KR", "KWT": "KW", "LAO": "LA", "LBN": "LB",
    "LBR": "LR", "LBY": "LY", "LCA": "LC", "LIE": "LI", "LKA": "LK", "LSO": "LS", "LTU": "LT",
    "LUX": "LU", "LVA": "LV", "MAC": "MO", "MAF": "MF", "MAR": "MA", "MCO": "MC", "MDA": "MD",
    "MDG": "MG", "MDV": "MV", "MEX": "MX", "MHL": "MH", "MKD": "MK", "MLI": "ML", "MLT": "MT",
    "MMR": "MM", "MNE": "ME", "MNG": "MN", "MNP": "MP", "MOZ": "MZ", "MRT": "MR", "MSR": "MS",
    "MTQ": "MQ", "MUS": "MU", "MWI": "MW", "MYS": "MY", "MYT": "YT", "NAM": "NA", "NCL": "NC",
    "NER": "NE", "NFK": "NF", "NGA": "NG", "NIC": "NI", "NIU": "NU", "NLD": "NL", "NOR": "NO",
    "NPL": "NP", "NRU": "NR", "NZL": "NZ", "OMN": "OM", "PAK": "PK", "PAN": "PA", "PCN": "PN",
    "PER": "PE", "PHL": "PH", "PLW": "PW", "PNG": "PG", "POL": "PL", "PRI": "PR", "PRK": "KP",
    "PRT": "PT", "PRY": "PY", "PSE": "PS", "PYF": "PF", "QAT": "QA", "REU": "RE", "ROU": "RO",
    "RUS": "RU", "RWA": "RW", "SAU": "SA", "SDN": "SD", "SEN": "SN", "SGP": "SG", "SGS": "GS",
    "SHN": "SH", "SJM": "SJ", "SLB": "SB", "SLE": "SL", "SLV": "SV", "SMR": "SM", "SOM": "SO",
    "SPM": "PM", "SRB": "RS", "SSD": "SS", "STP": "ST", "SUR": "SR", "SVK": "SK", "SVN": "SI",
    "SWE": "SE", "SWZ": "SZ", "SXM": "SX", "SYC": "SC", "SYR": "SY", "TCA": "TC", "TCD": "TD",
    "TGO": "TG", "THA": "TH", "TJK": "TJ", "TKL": "TK", "TKM": "TM", "TLS": "TL", "TON": "TO",
    "TTO": "TT", "TUN": "TN", "TUR": "TR", "TUV": "TV", "TWN": "TW", "TZA": "TZ", "UGA": "UG",
    "UKR": "UA", "UMI": "UM", "URY": "UY", "USA": "US", "UZB": "UZ", "VAT": "VA", "VCT": "VC",
    "VEN": "VE", "VGB": "VG", "VIR": "VI", "VNM": "VN", "VUT": "VU", "WLF": "WF", "WSM": "WS",
    "XKX": "XK", "YEM": "YE", "ZAF": "ZA", "ZMB": "ZM", "ZWE": "ZW",
}

REGION_CODES = {
    # US States & DC
    "AL": "alabama", "AK": "alaska", "AZ": "arizona", "AR": "arkansas", "CA": "california",
    "CO": "colorado", "CT": "connecticut", "DE": "delaware", "DC": "district of columbia",
    "FL": "florida", "GA": "georgia", "HI": "hawaii", "ID": "idaho", "IL": "illinois",
    "IN": "indiana", "IA": "iowa", "KS": "kansas", "KY": "kentucky", "LA": "louisiana",
    "ME": "maine", "MD": "maryland", "MA": "massachusetts", "MI": "michigan", "MN": "minnesota",
    "MS": "mississippi", "MO": "missouri", "MT": "montana", "NE": "nebraska", "NV": "nevada",
    "NH": "new hampshire", "NJ": "new jersey", "NM": "new mexico", "NY": "new york",
    "NC": "north carolina", "ND": "north dakota", "OH": "ohio", "OK": "oklahoma", "OR": "oregon",
    "PA": "pennsylvania", "RI": "rhode island", "SC": "south carolina", "SD": "south dakota",
    "TN": "tennessee", "TX": "texas", "UT": "utah", "VT": "vermont", "VA": "virginia",
    "WA": "washington", "WV": "west virginia", "WI": "wisconsin", "WY": "wyoming",
    # Canada
    "AB": "alberta", "BC": "british columbia", "MB": "manitoba", "NB": "new brunswick",
    "NL": "newfoundland and labrador", "NS": "nova scotia", "NT": "northwest territories",
    "NU": "nunavut", "ON": "ontario", "PE": "prince edward island", "QC": "quebec",
    "SK": "saskatchewan", "YT": "yukon",
    # Australia
    "NSW": "new south wales", "VIC": "victoria", "QLD": "queensland", "WA": "western australia",
    "SA": "south australia", "TAS": "tasmania", "ACT": "australian capital territory",
}

LAYER_ALIASES = {
    "venue": {"venue", "landmark", "campus"},
    "address": {"address", "parcel"},
    "borough": {"macrohood", "neighbourhood", "locality"},
    "macrohood": {"macrohood", "neighbourhood", "locality"},
    "localadmin": {"locality", "county", "macrohood"},
    "dependency": {"country", "region"},
    "macroregion": {"region", "county"},
    "macrocounty": {"region", "county"},
}


def norm(s: Any) -> str:
    if s is None:
        return ""
    de = unicodedata.normalize("NFKD", str(s))
    folded = "".join(c for c in de if not unicodedata.combining(c)).lower()
    return " ".join(folded.replace("-", " ").replace(".", " ").split())


def haversine_m(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    r = 6_371_000.0
    p1, p2 = math.radians(lat1), math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp / 2) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl / 2) ** 2
    return 2.0 * r * math.asin(min(1.0, math.sqrt(a)))


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def ensure_zip(cache_dir: Path) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    path = cache_dir / ZIP_NAME
    if not path.is_file():
        print(f"[pelias-acceptance] downloading {ZIP_URL} -> {path} ...", flush=True)
        urllib.request.urlretrieve(ZIP_URL, str(path))
    return path


def compose_structured(inp: dict[str, Any]) -> str:
    parts = [
        str(inp[k]).strip()
        for k in ("address", "neighbourhood", "borough", "locality", "county", "region", "postalcode", "country")
        if inp.get(k) and str(inp[k]).strip()
    ]
    return ", ".join(parts)


def parse_cases(zip_path: Path) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    with zipfile.ZipFile(zip_path) as zf:
        for name in sorted(zf.namelist()):
            if "/test_cases/" not in name or not name.endswith(".json"):
                continue
            fname = name.split("/")[-1]
            data = json.loads(zf.read(name).decode("utf-8"))
            ep = (data.get("endpoint") or "search").strip()
            if ep not in ("search", "autocomplete", "reverse", "search/structured"):
                continue
            base_in = data.get("in") or {}
            is_abbrev_admin = any(tok in fname for tok in ABBREV_ADMIN_TOKENS)
            for idx, t in enumerate(data.get("tests") or []):
                if t.get("status") == "skip":
                    continue
                inp = dict(base_in)
                inp.update(t.get("in") or {})
                if any(k in PELIAS_ONLY_IN for k in inp):
                    continue
                exp = t.get("expected") or {}
                raw_props = exp.get("properties")
                prop_list: list[dict[str, Any]] = []
                if isinstance(raw_props, dict):
                    prop_list = [raw_props]
                elif isinstance(raw_props, list):
                    prop_list = [p for p in raw_props if isinstance(p, dict)]
                clean_props = [
                    {k: v for k, v in p.items() if k in PORTABLE_PROP_KEYS and v is not None}
                    for p in prop_list
                ]
                clean_props = [p for p in clean_props if p]
                raw_coords = exp.get("coordinates")
                coords: list[tuple[float, float]] = []
                if isinstance(raw_coords, list) and raw_coords:
                    if isinstance(raw_coords[0], (int, float)) and len(raw_coords) >= 2:
                        coords.append((float(raw_coords[1]), float(raw_coords[0])))
                    elif isinstance(raw_coords[0], list):
                        for c in raw_coords:
                            if isinstance(c, list) and len(c) >= 2 and isinstance(c[0], (int, float)):
                                coords.append((float(c[1]), float(c[0])))
                if not coords and not clean_props:
                    continue

                if ep in ("search", "autocomplete") and not str(inp.get("text") or "").strip():
                    continue
                if ep == "reverse" and ("point.lat" not in inp or "point.lon" not in inp):
                    continue
                if ep == "search/structured" and not compose_structured(inp):
                    continue

                focus: tuple[float, float] | None = None
                if "focus.point.lat" in inp and "focus.point.lon" in inp:
                    try:
                        focus = (float(inp["focus.point.lat"]), float(inp["focus.point.lon"]))
                    except (TypeError, ValueError):
                        focus = None

                out.append(
                    {
                        "id": f"{fname}#{idx}",
                        "file": fname,
                        "endpoint": ep,
                        "abbrev_admin": is_abbrev_admin,
                        "in": inp,
                        "focus": focus,
                        "coords": coords,
                        "props": clean_props,
                        "priority_thresh": max(1, int(exp.get("priorityThresh", 5))),
                        "distance_thresh_m": float(exp.get("distanceThresh", 5000.0)),
                    }
                )
    return out


def hit_matches_props(hit: dict[str, Any], expected: dict[str, Any]) -> bool:
    comps = hit.get("components") or {}
    h_name = norm(hit.get("name"))
    h_label = norm(hit.get("label"))
    h_layer = norm(hit.get("layer"))

    for key, val in expected.items():
        if key == "layer":
            ev = norm(val)
            allowed = LAYER_ALIASES.get(ev, {ev})
            if h_layer not in allowed:
                return False
        elif key == "country_a":
            ev = str(val).strip().upper()
            iso2 = ISO3_TO_ISO2.get(ev, ev)
            got_cc = str(comps.get("country_code") or "").strip().upper()
            if got_cc and got_cc != iso2:
                return False
            if not got_cc:
                return False
        elif key == "region_a":
            ev_up = str(val).strip().upper()
            ev_name = REGION_CODES.get(ev_up, norm(val))
            got_reg = norm(comps.get("region") or comps.get("county") or (hit.get("name") if h_layer == "region" else ""))
            if not got_reg or (ev_name not in got_reg and got_reg != norm(val)):
                return False
        elif key == "name":
            ev = norm(val)
            if ev not in h_name and h_name not in ev and ev not in h_label:
                return False
        elif key == "label":
            ev = norm(val)
            toks = [t for t in ev.replace(",", " ").split() if len(t) >= 2]
            if not all(t in h_label for t in toks):
                return False
        elif key == "housenumber":
            got = norm(hit.get("housenumber") or comps.get("housenumber"))
            if got != norm(val):
                return False
        elif key == "street":
            ev = norm(val)
            got = norm(comps.get("street") or (hit.get("name") if h_layer == "street" else ""))
            if not got or (ev not in got and got not in ev and ev not in h_label):
                return False
        elif key == "postalcode":
            ev = norm(val).replace(" ", "")
            got = norm(hit.get("postcode") or comps.get("postcode")).replace(" ", "")
            if not got or (ev not in got and not got.startswith(ev)):
                return False
        elif key in ("neighbourhood", "borough"):
            ev = norm(val)
            got = " ".join([norm(comps.get("neighbourhood")), norm(comps.get("locality")), h_name, h_label])
            if ev not in got:
                return False
        elif key in ("locality", "localadmin"):
            ev = norm(val)
            got = " ".join([norm(comps.get("locality")), norm(comps.get("county")), h_name if h_layer == "locality" else "", h_label])
            if ev not in got:
                return False
        elif key == "county":
            ev = norm(val)
            got = " ".join([norm(comps.get("county")), norm(comps.get("locality")), h_label])
            if ev not in got:
                return False
        elif key == "region":
            ev = norm(val)
            got = " ".join([norm(comps.get("region")), h_name if h_layer == "region" else "", h_label])
            if ev not in got:
                return False
        elif key in ("country", "dependency"):
            ev = norm(val)
            got = " ".join([norm(comps.get("country")), h_name if h_layer == "country" else "", h_label])
            if ev not in got:
                return False
    return True


def eval_case_results(c: dict[str, Any], results: list[dict[str, Any]]) -> bool:
    if not results:
        return False
    window = results[: c["priority_thresh"]]
    if c["coords"]:
        coord_ok = any(
            haversine_m(float(h["lat"]), float(h["lon"]), tlat, tlon) <= c["distance_thresh_m"]
            for h in window
            for tlat, tlon in c["coords"]
        )
        if not coord_ok:
            return False
    if c["props"]:
        return any(hit_matches_props(h, p) for h in window for p in c["props"])
    return True


def run_batch_search(bin_path: Path, txg_db: Path, cases: list[dict[str, Any]], threads: int) -> dict[str, list[dict[str, Any]]]:
    if not cases:
        return {}
    with tempfile.NamedTemporaryFile("w", suffix=".ndjson", encoding="utf-8", delete=False) as fin:
        in_path = Path(fin.name)
        for c in cases:
            fin.write(json.dumps({"id": c["id"], "query": str(c["in"]["text"]).strip()}, ensure_ascii=False) + "\n")
    out_path = in_path.with_suffix(".out.ndjson")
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
                "5",
                "--threads",
                str(threads),
            ],
            check=True,
        )
        out: dict[str, list[dict[str, Any]]] = {}
        with out_path.open("r", encoding="utf-8") as fout:
            for line in fout:
                line = line.strip()
                if not line:
                    continue
                rec = json.loads(line)
                out[str(rec["id"])] = rec.get("results") or []
        return out
    finally:
        in_path.unlink(missing_ok=True)
        out_path.unlink(missing_ok=True)


def run_single_txg(bin_path: Path, txg_db: Path, c: dict[str, Any]) -> tuple[str, list[dict[str, Any]]]:
    ep = c["endpoint"]
    if ep == "reverse":
        cmd = [
            str(bin_path),
            "txg",
            "--txg",
            str(txg_db),
            "--mode",
            "reverse",
            "--lat",
            str(c["in"]["point.lat"]),
            "--lon",
            str(c["in"]["point.lon"]),
            "--limit",
            "5",
            "--json",
        ]
    elif ep == "autocomplete":
        cmd = [
            str(bin_path),
            "txg",
            "--txg",
            str(txg_db),
            "--mode",
            "autocomplete",
            "--limit",
            "5",
            "--json",
            str(c["in"]["text"]).strip(),
        ]
    elif ep == "search/structured":
        cmd = [
            str(bin_path),
            "txg",
            "--txg",
            str(txg_db),
            "--mode",
            "search",
            "--limit",
            "5",
            "--json",
            compose_structured(c["in"]),
        ]
    else:
        cmd = [
            str(bin_path),
            "txg",
            "--txg",
            str(txg_db),
            "--mode",
            "search",
            "--limit",
            "5",
            "--json",
            str(c["in"]["text"]).strip(),
        ]
    if c["focus"] is not None and ep != "reverse":
        cmd += ["--focus-lat", f"{c['focus'][0]:.5f}", "--focus-lon", f"{c['focus'][1]:.5f}"]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=20)
    if proc.returncode != 0 or not proc.stdout.strip():
        return c["id"], []
    data = json.loads(proc.stdout)
    return c["id"], data.get("results") or []


def main() -> None:
    ap = argparse.ArgumentParser(description="Run portable pelias/acceptance-tests cases against texspace TXG v4.")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--threads", type=int, default=0)
    ap.add_argument("--workers", type=int, default=12)
    ap.add_argument("--cache-dir", type=Path, default=Path("eval/cache/pelias_acceptance"))
    ap.add_argument("--report", type=Path, default=Path("eval/pelias_acceptance_report.md"))
    args = ap.parse_args()

    finish_evidence = start_run(args.report, args.txg_db, args.bin)
    zip_path = ensure_zip(args.cache_dir)
    cases = parse_cases(zip_path)

    unfocused_search = [c for c in cases if c["endpoint"] == "search" and c["focus"] is None]
    cli_cases = [c for c in cases if not (c["endpoint"] == "search" and c["focus"] is None)]

    t0 = time.perf_counter()
    results_map = run_batch_search(args.bin, args.txg_db, unfocused_search, args.threads)
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        for cid, res in pool.map(lambda c: run_single_txg(args.bin, args.txg_db, c), cli_cases):
            results_map[cid] = res
    elapsed = time.perf_counter() - t0

    passed_map = {c["id"]: eval_case_results(c, results_map.get(c["id"]) or []) for c in cases}

    suites = [
        ("overall_portable", cases),
        ("abbrev_and_admin", [c for c in cases if c["abbrev_admin"]]),
        ("search_portable", [c for c in cases if c["endpoint"] == "search"]),
        ("autocomplete_portable", [c for c in cases if c["endpoint"] == "autocomplete"]),
        ("reverse_and_structured", [c for c in cases if c["endpoint"] in ("reverse", "search/structured")]),
    ]

    now = dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    lines = [
        "# Pelias Acceptance-Tests Portable Benchmark Report",
        "",
        f"- **Updated:** {now}",
        "- **Source:** `pelias/acceptance-tests` (MIT, engine-agnostic subset excluding Pelias-only `boundary.gid`, `sources`, `layers`, `boundary.country`, `boundary.rect.*`, `boundary.circle.*`, `categories`, `ids`)",
        f"- **TXG Archive:** `{args.txg_db}`",
        f"- **Cases evaluated:** {len(cases)} ({elapsed:.1f}s)",
        "",
        "## 1. Summary",
        "",
        "| Suite | Passed | Total | Pass Rate |",
        "|---|---:|---:|---:|",
    ]
    for sname, srows in suites:
        sp = sum(1 for c in srows if passed_map[c["id"]])
        lines.append(f"| `{sname}` | {sp} | {len(srows)} | {pct(sp, len(srows))} |")
        print(f"  {sname:24s}: {sp:3d}/{len(srows):3d} ({pct(sp, len(srows))})")
    lines.append("")

    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text("\n".join(lines), encoding="utf-8")
    finish_evidence()
    print(f"Wrote {args.report} ({len(cases)} cases, {elapsed:.1f}s)")


if __name__ == "__main__":
    main()
