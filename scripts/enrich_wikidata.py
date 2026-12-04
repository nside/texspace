#!/usr/bin/env python3
"""Fetch CC0 Wikidata geolocated landmarks, civic POIs, transit hubs, global prominence
(Wikipedia sitelink counts), and multilingual / colloquial aliases via QLever Wikidata SPARQL.

Outputs:
  data/global/staging/_wikidata_landmarks.tsv
  Columns: qid \\t name \\t layer \\t sitelinks \\t lat \\t lon \\t alt_names

License: Wikidata CC0 1.0 Universal (Public Domain Dedication).
"""

from __future__ import annotations

import argparse
import re
import subprocess
import time
from collections import defaultdict
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT_TSV = ROOT / "data" / "global" / "staging" / "_wikidata_landmarks.tsv"
QLEVER_URL = "https://qlever.cs.uni-freiburg.de/api/wikidata"
UA = "texspace-wikidata-builder/1.0 (+https://texspace.dev)"

POINT_RE = re.compile(r"POINT\(\s*(-?[0-9.eE+-]+)\s+(-?[0-9.eE+-]+)\s*\)")
QID_RE = re.compile(r"(Q\d+)")
LIT_RE = re.compile(r'^"(.*)"(?:@[a-zA-Z0-9-]+|\^\^<[^>]+>)?$')

# (group_name, layer, min_sitelinks, use_subclass_1hop, wikidata_class_qids)
CLASS_GROUPS: list[tuple[str, str, int, bool, list[str]]] = [
    (
        "campus_aviation",
        "campus",
        2,
        True,
        ["Q3918", "Q189004", "Q1248784", "Q644371"],
    ),
    (
        "civic_cultural",
        "landmark",
        2,
        True,
        [
            "Q33506", "Q207694", "Q7075", "Q16917", "Q153562", "Q24354",
            "Q1060829", "Q25550691", "Q543654", "Q3579100", "Q1137809",
            "Q3917681", "Q1378975", "Q13226383", "Q3469910",
        ],
    ),
    (
        "parks_monuments",
        "landmark",
        3,
        True,
        [
            "Q22698", "Q22746", "Q46169", "Q167346", "Q43501", "Q2281788",
            "Q4989906", "Q23413", "Q16560", "Q2977", "Q44539", "Q697295",
            "Q32815", "Q12280", "Q12518", "Q11303", "Q483110", "Q641226",
            "Q174782", "Q39715", "Q839954", "Q570116", "Q863454", "Q1440300",
            "Q162875", "Q179700", "Q163687", "Q1081138", "Q9259",
            "Q143912", "Q1785071", "Q751876",
        ],
    ),
    (
        "natural_iconic",
        "landmark",
        8,
        True,
        [
            "Q8502", "Q8072", "Q23442", "Q23397", "Q34038", "Q150784",
            "Q40080", "Q16970", "Q41176", "Q811979",
            "Q44782", "Q187223", "Q1324633", "Q39594",
        ],
    ),
    (
        "transit_stations",
        "landmark",
        2,
        True,
        [
            "Q55488", "Q928830", "Q494829", "Q133442",
            "Q14562709", "Q15977767", "Q19645225", "Q2005471", "Q11092154",
        ],
    ),
    (
        "neighborhoods",
        "neighbourhood",
        5,
        False,
        ["Q123705", "Q149621", "Q253019", "Q3032114", "Q2983893"],
    ),
    (
        "major_cities",
        "locality",
        12,
        True,
        ["Q515", "Q1549591", "Q5119", "Q200250"],
    ),
]

LAYER_PRIORITY = {
    "locality": 6,
    "neighbourhood": 5,
    "campus": 4,
    "landmark": 3,
    "venue": 2,
}

ALIAS_LANGS = ("en", "fr", "de", "es", "it", "pt", "nl", "pl", "ja", "zh", "ko", "ru", "ar")


def unquote_tsv_literal(val: str) -> str:
    val = val.strip()
    m = LIT_RE.match(val)
    if m:
        s = m.group(1)
        s = s.replace('\\"', '"').replace("\\n", " ").replace("\\t", " ").replace("\\\\", "\\")
        return s.strip()
    return val.strip('"').strip()


def run_qlever_tsv(sparql: str, timeout: int = 180) -> list[list[str]]:
    for attempt in range(4):
        try:
            res = subprocess.run(
                [
                    "curl", "-fsSL", "--max-time", str(timeout),
                    "-A", UA,
                    "--data-urlencode", f"query={sparql}",
                    "--data-urlencode", "action=tsv_export",
                    QLEVER_URL,
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            lines = res.stdout.splitlines()
            if not lines:
                return []
            return [ln.split("\t") for ln in lines[1:] if ln.strip()]
        except subprocess.CalledProcessError as e:
            if attempt == 3:
                raise RuntimeError(f"QLever curl failed: {e.stderr}") from e
            wait = 3.0 * (attempt + 1)
            print(f"  [qlever] retry {attempt+1} after error: {e.stderr.strip()[:120]} (sleep {wait}s)", flush=True)
            time.sleep(wait)
    return []


def fetch_iata_airports() -> tuple[dict[str, tuple[str, str, int, float, float]], dict[str, list[str]]]:
    """Fetch ALL geolocated commercial/regional IATA airports (`wdt:P238`) under Wikidata CC0."""
    sparql = """
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wikibase: <http://wikiba.se/ontology#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
SELECT ?item ?label ?iata ?sl ?coord WHERE {
  ?item wdt:P238 ?iata .
  ?item wdt:P625 ?coord .
  ?item wikibase:sitelinks ?sl .
  ?item rdfs:label ?label .
  FILTER(LANG(?label) = "en")
}
"""
    t0 = time.perf_counter()
    rows = run_qlever_tsv(sparql)
    out: dict[str, tuple[str, str, int, float, float]] = {}
    aliases: dict[str, list[str]] = defaultdict(list)
    seen: dict[str, set[str]] = defaultdict(set)
    for cols in rows:
        if len(cols) < 5:
            continue
        qm = QID_RE.search(cols[0])
        pm = POINT_RE.search(cols[4])
        if not qm or not pm:
            continue
        qid = qm.group(1)
        lbl = unquote_tsv_literal(cols[1])
        iata = unquote_tsv_literal(cols[2]).strip().upper()
        if not lbl or len(lbl) > 90 or len(iata) != 3 or not iata.isalpha():
            continue
        try:
            sl = max(int(float(unquote_tsv_literal(cols[3]))), 18)
            lon = float(pm.group(1))
            lat = float(pm.group(2))
        except ValueError:
            continue
        if abs(lat) > 90.0 or abs(lon) > 180.0 or (abs(lat) < 0.01 and abs(lon) < 0.01):
            continue
        if qid not in out:
            out[qid] = (lbl, "campus", sl, lat, lon)
            seen[qid].add(lbl.lower())
        for form in (iata, f"{iata} Airport", f"{iata} International Airport"):
            fl = form.lower()
            if fl not in seen[qid]:
                seen[qid].add(fl)
                aliases[qid].append(form)
    print(f"  [wikidata:iata_airports] {len(out):,} CC0 IATA airports ({time.perf_counter()-t0:.1f}s)", flush=True)
    return out, aliases


def fetch_city_populations() -> dict[str, int]:
    """Fetch `wdt:P1082` populations for notable Wikidata cities (incl. 1-hop subclasses like US cities)."""
    sparql = """
PREFIX wd: <http://www.wikidata.org/entity/>
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wikibase: <http://wikiba.se/ontology#>
SELECT ?item (MAX(?pop) AS ?maxpop) WHERE {
  VALUES ?cls { wd:Q515 wd:Q1549591 wd:Q5119 wd:Q200250 }
  ?item wdt:P31/wdt:P279? ?cls .
  ?item wdt:P625 ?coord .
  ?item wdt:P1082 ?pop .
  ?item wikibase:sitelinks ?sl .
  FILTER(?sl >= 6)
}
GROUP BY ?item
"""
    t0 = time.perf_counter()
    pops: dict[str, int] = {}
    for cols in run_qlever_tsv(sparql):
        if len(cols) < 2:
            continue
        qm = QID_RE.search(cols[0])
        if not qm:
            continue
        try:
            p = int(float(unquote_tsv_literal(cols[1])))
        except ValueError:
            continue
        if p > 0:
            pops[qm.group(1)] = max(pops.get(qm.group(1), 0), p)
    print(f"  [wikidata:city_pops] {len(pops):,} city populations ({time.perf_counter()-t0:.1f}s)", flush=True)
    return pops


def fetch_group_entities(
    name: str, layer: str, min_sl: int, use_sub: bool, classes: list[str]
) -> dict[str, tuple[str, str, int, float, float]]:
    values = " ".join(f"wd:{c}" for c in classes)
    pat = "?item wdt:P31/wdt:P279? ?cls ." if use_sub else "?item wdt:P31 ?cls ."
    sparql = f"""
PREFIX wd: <http://www.wikidata.org/entity/>
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wikibase: <http://wikiba.se/ontology#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
SELECT DISTINCT ?item ?label ?sl ?coord WHERE {{
  VALUES ?cls {{ {values} }}
  {pat}
  ?item wdt:P625 ?coord .
  ?item wikibase:sitelinks ?sl .
  FILTER(?sl >= {min_sl})
  ?item rdfs:label ?label .
  FILTER(LANG(?label) = "en")
}}
"""
    t0 = time.perf_counter()
    rows = run_qlever_tsv(sparql)
    out: dict[str, tuple[str, str, int, float, float]] = {}
    for cols in rows:
        if len(cols) < 4:
            continue
        qm = QID_RE.search(cols[0])
        pm = POINT_RE.search(cols[3])
        if not qm or not pm:
            continue
        qid = qm.group(1)
        if qid in out:
            continue
        lbl = unquote_tsv_literal(cols[1])
        if not lbl or len(lbl) > 90 or "\t" in lbl:
            continue
        try:
            sl = int(float(unquote_tsv_literal(cols[2])))
            lon = float(pm.group(1))
            lat = float(pm.group(2))
        except ValueError:
            continue
        if abs(lat) > 90.0 or abs(lon) > 180.0 or (abs(lat) < 0.01 and abs(lon) < 0.01):
            continue
        out[qid] = (lbl, layer, sl, lat, lon)
    print(f"  [wikidata:{name}] {len(out):,} entities ({time.perf_counter()-t0:.1f}s)", flush=True)
    return out


def fetch_aliases_for_group(
    name: str, min_sl: int, use_sub: bool, classes: list[str], keep_qids: set[str]
) -> dict[str, list[str]]:
    """Fetch English skos:altLabel + major multilingual rdfs:label aliases for notable entities."""
    values = " ".join(f"wd:{c}" for c in classes)
    pat = "?item wdt:P31/wdt:P279? ?cls ." if use_sub else "?item wdt:P31 ?cls ."
    aliases: dict[str, list[str]] = defaultdict(list)
    seen_per_qid: dict[str, set[str]] = defaultdict(set)

    # 1. English colloquial aliases (MoMA, The Met, Big Ben, El Prado, SF City Hall, etc.)
    #    Skipped for `major_cities` & `neighborhoods` because Wikidata `en skos:altLabel`
    #    contains ancient historical names (`Amman` -> `Philadelphia`, `Herat` -> `Alexandria`)
    #    and poetic nicknames (`Mediterranean's Bride`); modern exonyms come from `rdfs:label` below.
    t0 = time.perf_counter()
    if name not in ("major_cities", "neighborhoods"):
        sparql_alt = f"""
PREFIX wd: <http://www.wikidata.org/entity/>
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wikibase: <http://wikiba.se/ontology#>
PREFIX skos: <http://www.w3.org/2004/02/skos/core#>
SELECT DISTINCT ?item ?alt WHERE {{
  VALUES ?cls {{ {values} }}
  {pat}
  ?item wdt:P625 ?coord .
  ?item wikibase:sitelinks ?sl .
  FILTER(?sl >= {max(min_sl, 4)})
  ?item skos:altLabel ?alt .
  FILTER(LANG(?alt) = "en")
}}
"""
        for cols in run_qlever_tsv(sparql_alt):
            if len(cols) < 2:
                continue
            qm = QID_RE.search(cols[0])
            if not qm:
                continue
            qid = qm.group(1)
            if qid not in keep_qids:
                continue
            val = unquote_tsv_literal(cols[1]).replace("|", " ").strip()
            if not val or len(val) > 72:
                continue
            low = val.lower()
            if low not in seen_per_qid[qid] and len(aliases[qid]) < 16:
                seen_per_qid[qid].add(low)
                aliases[qid].append(val)

    # 2. Multilingual native/exonym labels for globally notable entities (sitelinks >= 10)
    lang_filter = " || ".join(f'LANG(?lbl) = "{lg}"' for lg in ALIAS_LANGS if lg != "en")
    sparql_ml = f"""
PREFIX wd: <http://www.wikidata.org/entity/>
PREFIX wdt: <http://www.wikidata.org/prop/direct/>
PREFIX wikibase: <http://wikiba.se/ontology#>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
SELECT DISTINCT ?item ?lbl WHERE {{
  VALUES ?cls {{ {values} }}
  {pat}
  ?item wdt:P625 ?coord .
  ?item wikibase:sitelinks ?sl .
  FILTER(?sl >= 10)
  ?item rdfs:label ?lbl .
  FILTER({lang_filter})
}}
"""
    for cols in run_qlever_tsv(sparql_ml):
        if len(cols) < 2:
            continue
        qm = QID_RE.search(cols[0])
        if not qm:
            continue
        qid = qm.group(1)
        if qid not in keep_qids:
            continue
        val = unquote_tsv_literal(cols[1]).replace("|", " ").strip()
        if not val or len(val) > 72:
            continue
        low = val.lower()
        if low not in seen_per_qid[qid] and len(aliases[qid]) < 28:
            seen_per_qid[qid].add(low)
            aliases[qid].append(val)

    print(
        f"  [wikidata:{name}:aliases] {sum(len(v) for v in aliases.values()):,} aliases "
        f"across {len(aliases):,} QIDs ({time.perf_counter()-t0:.1f}s)",
        flush=True,
    )
    return aliases


def main() -> None:
    ap = argparse.ArgumentParser(description="Export Wikidata CC0 landmarks, prominence & aliases via QLever")
    ap.add_argument("--out", type=Path, default=OUT_TSV)
    ap.add_argument("--force", action="store_true")
    args = ap.parse_args()

    if args.out.exists() and args.out.stat().st_size > 1_000_000 and not args.force:
        print(f"[wikidata] using cached {args.out} ({args.out.stat().st_size/(1024*1024):.1f} MB)")
        return

    t0 = time.perf_counter()
    merged: dict[str, tuple[str, str, int, float, float]] = {}
    all_aliases: dict[str, list[str]] = defaultdict(list)
    seen_alias_low: dict[str, set[str]] = defaultdict(set)

    # Also include towns/cities with >= 5 sitelinks + population so Wikidata fully replaces GeoNames cities
    iata_ents, iata_aliases = fetch_iata_airports()
    for qid, rec in iata_ents.items():
        merged[qid] = rec
        seen_alias_low[qid].add(rec[0].lower())
    for qid, vals in iata_aliases.items():
        for v in vals:
            vl = v.lower()
            if vl not in seen_alias_low[qid]:
                seen_alias_low[qid].add(vl)
                all_aliases[qid].append(v)

    for gname, layer, min_sl, use_sub, classes in CLASS_GROUPS:
        grp = fetch_group_entities(gname, layer, min_sl, use_sub, classes)
        for qid, rec in grp.items():
            prev = merged.get(qid)
            if prev is None or LAYER_PRIORITY[rec[1]] > LAYER_PRIORITY[prev[1]]:
                merged[qid] = rec
            seen_alias_low[qid].add(rec[0].lower())
        als = fetch_aliases_for_group(gname, min_sl, use_sub, classes, set(grp.keys()))
        for qid, vals in als.items():
            for v in vals:
                vl = v.lower()
                if vl not in seen_alias_low[qid] and len(all_aliases[qid]) < 30:
                    seen_alias_low[qid].add(vl)
                    all_aliases[qid].append(v)

    city_pops = fetch_city_populations()

    args.out.parent.mkdir(parents=True, exist_ok=True)
    tmp = args.out.with_suffix(".tmp.tsv")
    with open(tmp, "w", encoding="utf-8") as f:
        f.write("qid\tname\tlayer\tsitelinks\tlat\tlon\talt_names\tpopulation\n")
        for qid, (lbl, layer, sl, lat, lon) in sorted(merged.items(), key=lambda kv: -kv[1][2]):
            alt_str = "|".join(all_aliases.get(qid, []))
            pop = city_pops.get(qid, 0)
            f.write(f"{qid}\t{lbl}\t{layer}\t{sl}\t{lat:.6f}\t{lon:.6f}\t{alt_str}\t{pop}\n")
    tmp.replace(args.out)
    print(
        f"[wikidata] wrote {len(merged):,} CC0 entities (incl. {len(iata_ents):,} IATA airports, "
        f"{len(city_pops):,} city pops) -> {args.out} "
        f"({args.out.stat().st_size/(1024*1024):.1f} MB) in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )


if __name__ == "__main__":
    main()
