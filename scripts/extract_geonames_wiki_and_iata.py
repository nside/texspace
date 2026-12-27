#!/usr/bin/env python3
"""Extract Wikipedia multilingual notoriety counts, airport IATA codes, and verified native aliases
from cached GeoNames `allCountries.zip` + `alternateNamesV2.zip`.

Outputs two compact TSVs under `data/global/staging/`:
  1. `_geonames_cities_wiki.tsv`    — all populated cities (pop >= 5,000) with Wikipedia link count
     (col 15) + merged multilingual aliases so bare-city prominence (e.g. Valencia ES vs VE,
     Paris FR vs TX, Toronto CA vs OH) uses true global Wikipedia + population notability.
  2. `_geonames_landmarks_wiki.tsv` — all Wikipedia-notable landmarks (`wiki_links >= 2`) plus
     all IATA commercial airports (`SFO`, `JFK`, `LHR`, `HND`, `DXB`, `SYD`, ...) with rich
     multilingual aliases (CJK, Hangul, Cyrillic, Arabic, Hebrew, European) and Wikipedia link counts.
"""

from __future__ import annotations

import time
import zipfile
from collections import defaultdict
from pathlib import Path

STAGING = Path("data/global/staging")
ALL_COUNTRIES_ZIP = STAGING / "_global_geonames_allCountries.zip"
ALT_NAMES_ZIP = STAGING / "_geonames_alternateNamesV2.zip"
OUT_CITIES = STAGING / "_geonames_cities_wiki.tsv"
OUT_LANDMARKS = STAGING / "_geonames_landmarks_wiki.tsv"

ALLOWED_LANGS = {
    "en", "zh", "zh-cn", "zh-tw", "ja", "ko", "fr", "de", "es", "it", "pt",
    "nl", "pl", "ru", "ar", "he", "hi", "th", "tr", "sv", "no", "da", "fi",
    "cs", "el", "vi", "id", "uk", "ro", "hu", "ca", "eu", "gl", "iata",
}


def main() -> None:
    t0 = time.perf_counter()
    assert ALL_COUNTRIES_ZIP.exists(), f"Missing {ALL_COUNTRIES_ZIP}"
    assert ALT_NAMES_ZIP.exists(), f"Missing {ALT_NAMES_ZIP}"

    # Pass 1: identify candidate geonameids from allCountries.zip (cities >= 5k + non-admin S/L/T/H)
    city_ids: set[int] = set()
    landmark_ids: set[int] = set()
    with zipfile.ZipFile(ALL_COUNTRIES_ZIP) as zf, zf.open("allCountries.txt") as src:
        for raw in src:
            cols = raw.split(b"\t")
            if len(cols) < 15:
                continue
            fc = cols[6]
            if fc == b"P":
                if cols[14].isdigit() and int(cols[14]) >= 5000:
                    city_ids.add(int(cols[0]))
            elif fc in (b"S", b"L", b"T", b"H"):
                landmark_ids.add(int(cols[0]))

    keep_ids = city_ids | landmark_ids
    print(
        f"[pass 1] indexed {len(city_ids):,} cities + {len(landmark_ids):,} candidate landmarks "
        f"in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )

    # Pass 2: stream alternateNamesV2.zip for Wikipedia presence, distinct language count
    # (true global multilingual notability!), IATA airport codes, & verified native names
    t1 = time.perf_counter()
    has_wiki: set[int] = set()
    lang_sets: dict[int, set[str]] = defaultdict(set)
    iata_map: dict[int, list[str]] = defaultdict(list)
    extra_alts: dict[int, list[str]] = defaultdict(list)

    with zipfile.ZipFile(ALT_NAMES_ZIP) as zf, zf.open("alternateNamesV2.txt") as src:
        for raw in src:
            cols = raw.split(b"\t")
            if len(cols) < 8:
                continue
            try:
                gid = int(cols[1])
            except ValueError:
                continue
            if gid not in keep_ids:
                continue
            lang = cols[2].decode("ascii", "ignore").lower()
            val = cols[3].decode("utf-8", "ignore").strip()
            if not val:
                continue
            if lang == "link" or "wikipedia.org/wiki/" in val:
                has_wiki.add(gid)
                continue
            if lang == "iata":
                code = val.strip().upper()
                if len(code) == 3 and code.isalpha() and code not in iata_map[gid]:
                    iata_map[gid].append(code)
                continue
            if lang and lang not in ("post", "wkdt", "unlc", "icao", "faac", "tcid", "abbr"):
                lang_sets[gid].add(lang)
            if lang in ALLOWED_LANGS:
                # Keep preferred/short/native names, capped cleanly per geonameid
                is_pref = cols[4] == b"1" or cols[5] == b"1"
                is_non_ascii = not val.isascii()
                if (is_pref or is_non_ascii or lang == "en") and len(val) <= 44:
                    cur = extra_alts[gid]
                    if len(cur) < 36 and "," not in val and "\t" not in val and "\n" not in val:
                        cur.append(val)

    print(
        f"[pass 2] parsed alternateNamesV2 in {time.perf_counter()-t1:.1f}s "
        f"(wiki_geoids={len(has_wiki):,}, multi_lang={len(lang_sets):,}, iata_airports={len(iata_map):,})",
        flush=True,
    )

    # Pass 3: emit enriched cities + Wikipedia-notable landmarks + IATA airports
    t2 = time.perf_counter()
    c_out = l_out = 0
    with (
        zipfile.ZipFile(ALL_COUNTRIES_ZIP) as zf,
        zf.open("allCountries.txt") as src,
        open(OUT_CITIES, "w", encoding="utf-8") as fc_dst,
        open(OUT_LANDMARKS, "w", encoding="utf-8") as fl_dst,
    ):
        for raw in src:
            cols = raw.decode("utf-8", "ignore").rstrip("\r\n").split("\t")
            if len(cols) < 15:
                continue
            try:
                gid = int(cols[0])
            except ValueError:
                continue
            if gid not in keep_ids:
                continue
            lcnt = len(lang_sets.get(gid, ()))
            wiki_flag = 1 if gid in has_wiki else 0
            # Effective global notoriety score: distinct ISO languages + Wikipedia bonus (+4)
            notoriety = lcnt + (4 if wiki_flag else 0)
            iatas = iata_map.get(gid, [])
            extras = extra_alts.get(gid, [])

            if gid in city_ids:
                add_list = list(dict.fromkeys(iatas + extras))
                if add_list:
                    merged = cols[3]
                    add_str = ",".join(add_list)
                    cols[3] = f"{merged},{add_str}" if merged else add_str
                # Store global multilingual notoriety count in column 15 (16th tab field)
                row = cols[:15] + [str(notoriety)]
                fc_dst.write("\t".join(row) + "\n")
                c_out += 1
            elif gid in landmark_ids:
                # Keep every Wikipedia-linked landmark (`has_wiki`) OR >= 5 distinct languages
                # OR official IATA commercial airport OR famous parliament/capitol
                fcode = cols[7]
                is_notable = (
                    (wiki_flag == 1 and (cols[6] in ("S", "L") or lcnt >= 2))
                    or lcnt >= 5
                    or bool(iatas)
                    or (
                        cols[6] == "S"
                        and fcode in ("CTRCM", "ADMF", "CAPI")
                        and any(k in cols[1].lower() for k in ("reichstag", "parliament", "capitol", "bundestag"))
                    )
                )
                if not is_notable:
                    continue
                airport_aliases = []
                for code in iatas:
                    airport_aliases.append(f"{code} Airport")
                    airport_aliases.append(f"{code} International Airport")
                add_list = list(dict.fromkeys(iatas + airport_aliases + extras))
                if add_list:
                    merged = cols[3]
                    add_str = ",".join(add_list)
                    cols[3] = f"{merged},{add_str}" if merged else add_str
                row = cols[:15] + [str(notoriety)]
                fl_dst.write("\t".join(row) + "\n")
                l_out += 1

    print(
        f"[pass 3] wrote {c_out:,} cities -> {OUT_CITIES} ({OUT_CITIES.stat().st_size/1e6:.1f} MB) "
        f"and {l_out:,} Wikipedia/IATA landmarks -> {OUT_LANDMARKS} ({OUT_LANDMARKS.stat().st_size/1e6:.1f} MB) "
        f"in {time.perf_counter()-t2:.1f}s",
        flush=True,
    )


if __name__ == "__main__":
    main()
