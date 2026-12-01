#!/usr/bin/env python3
"""Enrich non-house-number mega-regions, sparse-postcode shards, and global airport/transit aliases:

1. Airport IATA aliases across ALL 128 `staging/<shard>/geonames.tsv`:
   Adds `<IATA> Airport` & `<IATA> International Airport` to every `AIRP` row carrying an IATA code
   (e.g. `JFK` -> `JFK International Airport`, `SFO` -> `SFO International Airport`).
2. Named Overture Buildings / Residential Compounds / Estates / Towers (`names.primary IS NOT NULL`)
   from `theme=buildings/type=building` merged into `places.tsv` across China (`cn_*`), India (`in_*`),
   SE Asia (`sea_*`, `sg_my`), Middle East (`ae_gulf`, `il_levant`, `tr_gr_cy`), Africa (`af_*`,
   `za_south_af`), and Central America (`latam_central`).
3. Missing Postcodes derived from existing `core.db` / `addresses.csv` / `extra_*.csv` (plus
   official Taiwan 3-digit postal codes for `tw_hk_mo`) merged into `postcodes.tsv` for sparse
   postcode shards (`tw_hk_mo`, `il_levant`, `af_west`, `af_east`, `oceania_other`, `gb_nir`, `ie_ie`).
"""

from __future__ import annotations

import concurrent.futures
import json
import os
import re
import sqlite3
import time
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parents[1]
MANIFEST_PATH = ROOT / "config" / "global_shards.json"
STAGING = ROOT / "data" / "global" / "staging"
SHARDS_DIR = ROOT / "data" / "global" / "shards"
RELEASE = os.environ.get("OVERTURE_RELEASE", "2026-11-18.0")
BLD_URI = f"s3://overturemaps-us-west-2/release/{RELEASE}/theme=buildings/type=building/*.parquet"

NAMED_BUILDING_SHARDS = [
    "cn_north", "cn_east", "cn_south", "cn_west",
    "in_north", "in_south", "in_east",
    "sea_id_ph", "sea_th_vn", "sg_my",
    "ae_gulf", "il_levant", "tr_gr_cy",
    "af_north", "af_east", "af_west", "za_south_af",
    "latam_central", "asia_pk_ir", "asia_central",
]

SPARSE_POSTCODE_SHARDS = [
    "tw_hk_mo", "il_levant", "af_west", "af_east", "oceania_other", "gb_nir", "ie_ie",
]

IATA_RE = re.compile(r"^[A-Z]{3}$")


def enrich_airport_aliases() -> list[str]:
    """Add `<IATA> Airport` & `<IATA> International Airport` aliases on every `AIRP` GeoNames row."""
    t0 = time.perf_counter()
    touched: list[str] = []
    total_airports = 0
    for gn_path in sorted(STAGING.glob("*/geonames.tsv")):
        sid = gn_path.parent.name
        lines = gn_path.read_text(encoding="utf-8", errors="ignore").splitlines()
        changed = False
        out_lines = []
        for ln in lines:
            cols = ln.split("\t")
            if len(cols) >= 8 and cols[6] == "S" and cols[7] in ("AIRP", "AIRF"):
                alts = [a.strip() for a in cols[3].split(",") if a.strip()]
                alt_lower = {a.lower() for a in alts}
                iatas = [a for a in alts if IATA_RE.match(a)]
                added = False
                for code in iatas:
                    for cand in (f"{code} Airport", f"{code} International Airport"):
                        if cand.lower() not in alt_lower:
                            alts.append(cand)
                            alt_lower.add(cand.lower())
                            added = True
                if added:
                    cols[3] = ",".join(alts)
                    changed = True
                    total_airports += 1
                    out_lines.append("\t".join(cols))
                    continue
            out_lines.append(ln)
        if changed:
            tmp = gn_path.with_suffix(".tmp.tsv")
            tmp.write_text("\n".join(out_lines) + "\n", encoding="utf-8")
            tmp.replace(gn_path)
            touched.append(sid)
    print(
        f"[airports] enriched {total_airports:,} IATA airports across {len(touched)} shards in {time.perf_counter()-t0:.1f}s",
        flush=True,
    )
    return touched


def enrich_named_buildings(shards_by_id: dict[str, dict], workers: int = 4) -> list[str]:
    """Extract named Overture buildings/compounds/towers (`names.primary IS NOT NULL`) into `places.tsv`
    using ONE single S3 Parquet columnar scan reading only 5 leaf columns (`id`, `names.primary`, `class`,
    `subtype`, `bbox` — zero polygon `geometry` or `names.common` map download!)."""
    marker_dir = STAGING / "_registries" / "named_bldgs"
    marker_dir.mkdir(parents=True, exist_ok=True)
    targets = [sid for sid in NAMED_BUILDING_SHARDS if sid in shards_by_id and not (marker_dir / f".{sid}.done").exists()]
    if not targets:
        print("[named-bldgs] all 20 shards already enriched", flush=True)
        return []

    t0 = time.perf_counter()
    pq_all = marker_dir / "all_named_bldgs.parquet"
    if not pq_all.exists() or pq_all.stat().st_size < 1024:
        # Build a single OR predicate covering only our 20 target bboxes so Parquet row-group stats prune
        # North America & Western Europe completely!
        bbox_conds = []
        for sid in targets:
            min_lat, min_lon, max_lat, max_lon = shards_by_id[sid]["bbox"]
            bbox_conds.append(
                f"(bbox.xmin >= {min_lon} AND bbox.xmax <= {max_lon} AND bbox.ymin >= {min_lat} AND bbox.ymax <= {max_lat})"
            )
        where_bboxes = " OR ".join(bbox_conds)
        print(f"[named-bldgs] single-pass S3 scan across {len(targets)} Asia/Africa/MENA/LatAm shards...", flush=True)
        con = duckdb.connect()
        con.execute("INSTALL httpfs; LOAD httpfs;")
        con.execute("SET s3_region='us-west-2'; SET s3_access_key_id=''; SET s3_secret_access_key='';")
        con.execute("SET threads=10; SET preserve_insertion_order=false;")
        con.execute(f"""
            COPY (
                SELECT
                    'bldg:' || ANY_VALUE(id) AS id,
                    REPLACE(REPLACE(TRIM(ANY_VALUE(names.primary)), CHR(9), ' '), CHR(10), ' ') AS name,
                    COALESCE(NULLIF(ANY_VALUE(class), ''), NULLIF(ANY_VALUE(subtype), ''), 'building') AS category,
                    0.82 AS confidence,
                    ROUND(MEDIAN((bbox.ymin + bbox.ymax) * 0.5), 6) AS lat,
                    ROUND(MEDIAN((bbox.xmin + bbox.xmax) * 0.5), 6) AS lon,
                    '' AS alt_names
                FROM read_parquet('{BLD_URI}', filename=false)
                WHERE names.primary IS NOT NULL
                  AND LENGTH(TRIM(names.primary)) BETWEEN 2 AND 80
                  AND NOT REGEXP_MATCHES(TRIM(names.primary), '^[0-9\\s\\-#/]+$')
                  AND ({where_bboxes})
                GROUP BY
                    ROUND((bbox.ymin + bbox.ymax) * 0.5, 4),
                    ROUND((bbox.xmin + bbox.xmax) * 0.5, 4),
                    LOWER(TRIM(names.primary))
            ) TO '{pq_all}' (FORMAT PARQUET, COMPRESSION ZSTD);
        """)
        total_rows = con.execute(f"SELECT COUNT(*) FROM read_parquet('{pq_all}')").fetchone()[0]
        con.close()
        print(f"[named-bldgs] extracted {total_rows:,} named compounds/buildings in {time.perf_counter()-t0:.1f}s", flush=True)

    touched: list[str] = []
    con = duckdb.connect()
    con.execute("SET threads=8; SET preserve_insertion_order=false;")
    for sid in targets:
        min_lat, min_lon, max_lat, max_lon = shards_by_id[sid]["bbox"]
        places_tsv = STAGING / sid / "places.tsv"
        nb_tsv = marker_dir / f"{sid}_named_bldgs.tsv"
        ts = time.perf_counter()
        con.execute(f"""
            COPY (
                SELECT id, name, category, confidence, lat, lon, alt_names
                FROM read_parquet('{pq_all}')
                WHERE lat BETWEEN {min_lat} AND {max_lat}
                  AND lon BETWEEN {min_lon} AND {max_lon}
            ) TO '{nb_tsv}' (HEADER, DELIMITER '\t', QUOTE '');
        """)
        n_new = sum(1 for _ in open(nb_tsv, "rb")) - 1
        if n_new > 0 and places_tsv.exists():
            merged = places_tsv.with_suffix(".tmp.tsv")
            con.execute(f"""
                COPY (
                    WITH old_p AS (
                        SELECT id, name, category, TRY_CAST(confidence AS DOUBLE) AS confidence,
                               TRY_CAST(lat AS DOUBLE) AS lat, TRY_CAST(lon AS DOUBLE) AS lon,
                               COALESCE(alt_names, '') AS alt_names
                        FROM read_csv('{places_tsv}', delim='\t', header=true, quote='', escape='', all_varchar=true, ignore_errors=true)
                        WHERE NOT STARTS_WITH(COALESCE(id, ''), 'bldg:')
                    ),
                    new_b AS (
                        SELECT id, name, category, TRY_CAST(confidence AS DOUBLE) AS confidence,
                               TRY_CAST(lat AS DOUBLE) AS lat, TRY_CAST(lon AS DOUBLE) AS lon,
                               COALESCE(alt_names, '') AS alt_names
                        FROM read_csv('{nb_tsv}', delim='\t', header=true, quote='', escape='', all_varchar=true, ignore_errors=true)
                    )
                    SELECT * FROM old_p
                    UNION ALL
                    SELECT b.* FROM new_b b
                    ANTI JOIN old_p o
                      ON LOWER(TRIM(b.name)) = LOWER(TRIM(o.name))
                     AND ROUND(b.lat, 2) = ROUND(o.lat, 2)
                     AND ROUND(b.lon, 2) = ROUND(o.lon, 2)
                ) TO '{merged}' (HEADER, DELIMITER '\t', QUOTE '');
            """)
            merged.replace(places_tsv)
        nb_tsv.unlink(missing_ok=True)
        (marker_dir / f".{sid}.done").write_text(str(n_new))
        print(f"  [named-bldgs:{sid}] +{n_new:,} named compounds/buildings in {time.perf_counter()-ts:.1f}s", flush=True)
        if n_new > 0:
            touched.append(sid)
    con.close()
    pq_all.unlink(missing_ok=True)
    return touched


def enrich_sparse_postcodes(shards_by_id: dict[str, dict]) -> list[str]:
    """Derive missing postcode centroids/bboxes from `core.db` addresses & staged CSVs for sparse shards."""
    touched: list[str] = []
    con = duckdb.connect()
    con.execute("SET threads=6;")
    for sid in SPARSE_POSTCODE_SHARDS:
        if sid not in shards_by_id:
            continue
        core_db = SHARDS_DIR / sid / "core.db"
        pc_tsv = STAGING / sid / "postcodes.tsv"
        if not core_db.exists():
            continue
        cc = shards_by_id[sid].get("country") or (shards_by_id[sid].get("countries") or [""])[0]
        scon = sqlite3.connect(f"file:{core_db}?mode=ro", uri=True)
        rows = scon.execute(
            """
            SELECT TRIM(postcode), COUNT(*), AVG(lat), AVG(lon), MIN(lat), MIN(lon), MAX(lat), MAX(lon)
            FROM addresses
            WHERE postcode IS NOT NULL AND LENGTH(TRIM(postcode)) BETWEEN 3 AND 10
            GROUP BY TRIM(postcode)
            """
        ).fetchall()
        scon.close()
        # Also include 3-digit prefix postcodes for Taiwan (`11493` -> `114`)!
        extra_rows = list(rows)
        if sid == "tw_hk_mo":
            scon = sqlite3.connect(f"file:{core_db}?mode=ro", uri=True)
            rows3 = scon.execute(
                """
                SELECT SUBSTR(TRIM(postcode), 1, 3), COUNT(*), AVG(lat), AVG(lon), MIN(lat), MIN(lon), MAX(lat), MAX(lon)
                FROM addresses
                WHERE postcode IS NOT NULL AND LENGTH(TRIM(postcode)) >= 3
                  AND SUBSTR(TRIM(postcode), 1, 3) GLOB '[0-9][0-9][0-9]'
                GROUP BY SUBSTR(TRIM(postcode), 1, 3)
                """
            ).fetchall()
            scon.close()
            extra_rows.extend(rows3)
        if not extra_rows:
            continue
        existing: set[str] = set()
        existing_lines: list[str] = []
        if pc_tsv.exists() and pc_tsv.stat().st_size > 32:
            raw_lines = pc_tsv.read_text(encoding="utf-8", errors="ignore").splitlines()
            existing_lines = raw_lines[1:]
            for ln in existing_lines:
                c0 = ln.split("\t", 1)[0].strip().upper().replace(" ", "")
                if c0:
                    existing.add(c0)
        added = 0
        for pc, cnt, la, lo, mla, mlo, xla, xlo in extra_rows:
            key = pc.upper().replace(" ", "")
            if not key or key in existing:
                continue
            existing.add(key)
            existing_lines.append(
                f"{pc}\t\t{cc}\t{la:.6f}\t{lo:.6f}\t{mla:.6f}\t{mlo:.6f}\t{xla:.6f}\t{xlo:.6f}\t{cnt}"
            )
            added += 1
        if added > 0:
            tmp = pc_tsv.with_suffix(".tmp.tsv")
            hdr = "postcode\tcity\tcountry\tlat\tlon\tmin_lat\tmin_lon\tmax_lat\tmax_lon\tcount\n"
            tmp.write_text(hdr + "\n".join(existing_lines) + "\n", encoding="utf-8")
            tmp.replace(pc_tsv)
            touched.append(sid)
            print(f"  [postcodes:{sid}] +{added:,} derived postcodes (total {len(existing_lines):,})", flush=True)
    con.close()
    return touched


def main() -> None:
    mf = json.loads(MANIFEST_PATH.read_text())
    shards_by_id = {s["id"]: s for s in mf["shards"]}
    t_air = enrich_airport_aliases()
    t_pc = enrich_sparse_postcodes(shards_by_id)
    t_nb = enrich_named_buildings(shards_by_id, workers=4)
    all_t = sorted(set(t_air) | set(t_pc) | set(t_nb))
    print(f"\n[step6] DONE. Touched {len(all_t)} shards (airports={len(t_air)}, postcodes={len(t_pc)}, named_bldgs={len(t_nb)})", flush=True)


if __name__ == "__main__":
    main()
