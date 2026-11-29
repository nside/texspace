#!/usr/bin/env python3
"""
Extract compact California + Hawaii subsets from downloaded Pelias raw sources:
  - Who's On First (WOF) admin + postalcode SQLite DBs -> data/subset/wof.sqlite
  - GeoNames US.txt (admin1 IN ('CA', 'HI')) -> data/subset/geonames.tsv
  - Address CSVs (normalized to standard OpenAddresses schema) -> data/subset/oa/*.csv

Writes schema & summary statistics to data/subset/stats.json.
"""

from __future__ import annotations

import argparse
import csv
import json
import sqlite3
import zipfile
from pathlib import Path

TARGET_STATES = {"CA", "HI"}
TARGET_REGION_NAMES = ("California", "Hawaii")

# Fallback bounding boxes for records missing region ancestry (e.g. standalone postalcodes)
# (min_lon, min_lat, max_lon, max_lat)
STATE_BBOXES = {
    "CA": (-124.55, 32.45, -114.05, 42.10),
    "HI": (-160.30, 18.85, -154.75, 22.30),
}


def bbox_overlaps_sql(prefix: str = "") -> str:
    clauses = []
    for min_lon, min_lat, max_lon, max_lat in STATE_BBOXES.values():
        clauses.append(
            f"({prefix}max_longitude >= {min_lon} AND {prefix}min_longitude <= {max_lon} "
            f"AND {prefix}max_latitude >= {min_lat} AND {prefix}min_latitude <= {max_lat})"
        )
    return "(" + " OR ".join(clauses) + ")"


def extract_wof(src_dbs: list[Path], out_db: Path) -> dict:
    if out_db.exists():
        out_db.unlink()

    out = sqlite3.connect(out_db)
    out.execute("PRAGMA page_size = 16384;")
    out.execute("PRAGMA journal_mode = OFF;")
    out.execute("PRAGMA synchronous = OFF;")
    out.execute("PRAGMA temp_store = MEMORY;")

    out.executescript(
        """
        CREATE TABLE spr (
            id INTEGER PRIMARY KEY,
            parent_id INTEGER,
            name TEXT,
            placetype TEXT,
            country TEXT,
            repo TEXT,
            latitude REAL,
            longitude REAL,
            min_latitude REAL,
            min_longitude REAL,
            max_latitude REAL,
            max_longitude REAL,
            is_current INTEGER,
            is_deprecated INTEGER,
            is_ceased INTEGER,
            is_superseded INTEGER,
            is_superseding INTEGER,
            superseded_by TEXT,
            supersedes TEXT,
            is_alt INTEGER,
            alt_label TEXT,
            lastmodified INTEGER
        );
        CREATE TABLE names (
            id INTEGER NOT NULL,
            placetype TEXT,
            country TEXT,
            language TEXT,
            extlang TEXT,
            script TEXT,
            region TEXT,
            variant TEXT,
            extension TEXT,
            privateuse TEXT,
            name TEXT,
            lastmodified INTEGER
        );
        CREATE TABLE ancestors (
            id INTEGER NOT NULL,
            ancestor_id INTEGER NOT NULL,
            ancestor_placetype TEXT,
            lastmodified INTEGER
        );
        CREATE TABLE geojson (
            id INTEGER NOT NULL,
            body TEXT,
            source TEXT,
            is_alt INTEGER,
            alt_label TEXT,
            lastmodified INTEGER
        );
        """
    )

    stats: dict = {"sources": {}, "placetypes": {}, "region_ids": {}}
    seen_ids: set[int] = set()
    known_region_ids: set[int] = set()

    # Pass 0: discover WOF region IDs for California and Hawaii from admin DB(s)
    for src_path in src_dbs:
        if not src_path.exists():
            continue
        src = sqlite3.connect(f"file:{src_path}?mode=ro", uri=True)
        tables = {
            row[0]
            for row in src.execute(
                "SELECT name FROM sqlite_master WHERE type='table'"
            ).fetchall()
        }
        if "spr" in tables:
            spr_cols_0 = {r[1] for r in src.execute("PRAGMA table_info(spr)").fetchall()}
            alt_0 = "AND COALESCE(is_alt, 0) = 0" if "is_alt" in spr_cols_0 else ""
            rows = src.execute(
                f"""
                SELECT id, name FROM spr
                WHERE placetype = 'region'
                  AND country = 'US'
                  AND name IN ('California', 'Hawaii')
                  AND COALESCE(is_deprecated, 0) = 0
                  AND COALESCE(is_ceased, 0) = 0
                  AND COALESCE(is_superseded, 0) = 0
                  {alt_0}
                """
            ).fetchall()
            for rid, rname in rows:
                known_region_ids.add(rid)
                stats["region_ids"][rname] = rid
        src.close()

    print(f"[WOF] Discovered CA/HI region IDs: {stats['region_ids']}")

    for src_path in src_dbs:
        if not src_path.exists():
            continue
        print(f"[WOF] Extracting from {src_path} ...")
        src = sqlite3.connect(f"file:{src_path}?mode=ro", uri=True)
        tables = {
            row[0]
            for row in src.execute(
                "SELECT name FROM sqlite_master WHERE type='table'"
            ).fetchall()
        }
        print(f"      Tables in {src_path.name}: {sorted(tables)}")

        if "spr" not in tables:
            src.close()
            continue

        spr_cols = [r[1] for r in src.execute("PRAGMA table_info(spr)").fetchall()]
        has_spr_alt = "is_alt" in spr_cols
        active_filter = "COALESCE(is_deprecated, 0) = 0 AND COALESCE(is_ceased, 0) = 0 AND COALESCE(is_superseded, 0) = 0"
        if has_spr_alt:
            active_filter += " AND COALESCE(is_alt, 0) = 0"

        matched_ids: set[int] = set()
        if "ancestors" in tables and known_region_ids:
            ph = ",".join("?" * len(known_region_ids))
            s_active = "COALESCE(s.is_deprecated, 0) = 0 AND COALESCE(s.is_ceased, 0) = 0 AND COALESCE(s.is_superseded, 0) = 0"
            if has_spr_alt:
                s_active += " AND COALESCE(s.is_alt, 0) = 0"
            rows = src.execute(
                f"""
                SELECT DISTINCT a.id
                FROM ancestors a
                JOIN spr s ON s.id = a.id
                WHERE a.ancestor_id IN ({ph})
                  AND {s_active}
                """,
                sorted(known_region_ids),
            ).fetchall()
            matched_ids.update(r[0] for r in rows)

        # Fallback for postalcode DBs or records without region ancestor links
        if not matched_ids:
            print("      No ancestor matches found; falling back to CA/HI ZIP prefix + bbox filter")
            where_bbox = bbox_overlaps_sql()
            # US ZIPs: CA = 90001-96162, HI = 96701-96898
            rows = src.execute(
                f"""
                SELECT id FROM spr
                WHERE {active_filter}
                  AND (
                    (placetype = 'postalcode' AND (
                        (name >= '90000' AND name <= '96199')
                        OR (name >= '96700' AND name <= '96899')
                    ))
                    OR (placetype != 'postalcode' AND {where_bbox}
                        AND placetype NOT IN ('earth', 'continent', 'empire', 'country', 'marinearea', 'ocean'))
                  )
                """
            ).fetchall()
            matched_ids.update(r[0] for r in rows)

        # Also include all ancestors of matched places (CA, HI, US, North America, etc.)
        ancestor_ids: set[int] = set(known_region_ids)
        if "ancestors" in tables and matched_ids:
            id_list = sorted(matched_ids)
            for i in range(0, len(id_list), 900):
                chunk = id_list[i : i + 900]
                ph = ",".join("?" * len(chunk))
                rows = src.execute(
                    f"SELECT DISTINCT ancestor_id FROM ancestors WHERE id IN ({ph})",
                    chunk,
                ).fetchall()
                ancestor_ids.update(r[0] for r in rows if r[0] is not None and r[0] > 0)

        all_ids = (matched_ids | ancestor_ids) - seen_ids
        seen_ids |= all_ids
        print(
            f"      Matched {len(matched_ids)} CA/HI records + {len(ancestor_ids)} ancestors -> {len(all_ids)} new unique IDs"
        )
        stats["sources"][src_path.name] = {
            "tables": sorted(tables),
            "spr_columns": spr_cols,
            "matched": len(matched_ids),
            "ancestors": len(ancestor_ids),
            "inserted": len(all_ids),
        }

        if not all_ids:
            src.close()
            continue

        target_spr_cols = [
            "id", "parent_id", "name", "placetype", "country", "repo",
            "latitude", "longitude", "min_latitude", "min_longitude",
            "max_latitude", "max_longitude", "is_current", "is_deprecated",
            "is_ceased", "is_superseded", "is_superseding", "superseded_by",
            "supersedes", "is_alt", "alt_label", "lastmodified",
        ]
        select_spr_expr = ", ".join(
            c if c in spr_cols else f"NULL AS {c}" for c in target_spr_cols
        )
        spr_alt_clause = "AND COALESCE(is_alt, 0) = 0" if has_spr_alt else ""

        id_list = sorted(all_ids)
        for i in range(0, len(id_list), 900):
            chunk = id_list[i : i + 900]
            ph = ",".join("?" * len(chunk))

            rows = src.execute(
                f"SELECT {select_spr_expr} FROM spr WHERE id IN ({ph}) {spr_alt_clause}",
                chunk,
            ).fetchall()
            out.executemany(
                f"INSERT OR IGNORE INTO spr ({','.join(target_spr_cols)}) VALUES ({','.join('?' * len(target_spr_cols))})",
                rows,
            )

            if "names" in tables:
                n_cols = [r[1] for r in src.execute("PRAGMA table_info(names)").fetchall()]
                target_n = [
                    "id", "placetype", "country", "language", "extlang", "script",
                    "region", "variant", "extension", "privateuse", "name", "lastmodified",
                ]
                sel_n = ", ".join(c if c in n_cols else f"NULL AS {c}" for c in target_n)
                nrows = src.execute(
                    f"SELECT {sel_n} FROM names WHERE id IN ({ph})", chunk
                ).fetchall()
                out.executemany(
                    f"INSERT INTO names ({','.join(target_n)}) VALUES ({','.join('?' * len(target_n))})",
                    nrows,
                )

            if "ancestors" in tables:
                a_cols = [r[1] for r in src.execute("PRAGMA table_info(ancestors)").fetchall()]
                target_a = ["id", "ancestor_id", "ancestor_placetype", "lastmodified"]
                sel_a = ", ".join(c if c in a_cols else f"NULL AS {c}" for c in target_a)
                arows = src.execute(
                    f"SELECT {sel_a} FROM ancestors WHERE id IN ({ph})", chunk
                ).fetchall()
                out.executemany(
                    f"INSERT INTO ancestors ({','.join(target_a)}) VALUES ({','.join('?' * len(target_a))})",
                    arows,
                )

            if "geojson" in tables:
                g_cols = [r[1] for r in src.execute("PRAGMA table_info(geojson)").fetchall()]
                target_g = ["id", "body", "source", "is_alt", "alt_label", "lastmodified"]
                sel_g = ", ".join(c if c in g_cols else f"NULL AS {c}" for c in target_g)
                alt_clause = "AND COALESCE(is_alt, 0) = 0" if "is_alt" in g_cols else ""
                grows = src.execute(
                    f"SELECT {sel_g} FROM geojson WHERE id IN ({ph}) {alt_clause}", chunk
                ).fetchall()
                out.executemany(
                    f"INSERT INTO geojson ({','.join(target_g)}) VALUES ({','.join('?' * len(target_g))})",
                    grows,
                )

        src.close()

    out.executescript(
        """
        CREATE INDEX idx_spr_placetype ON spr(placetype);
        CREATE INDEX idx_names_id ON names(id);
        CREATE INDEX idx_ancestors_id ON ancestors(id);
        CREATE INDEX idx_geojson_id ON geojson(id);
        ANALYZE;
        """
    )
    out.commit()

    for pt, cnt in out.execute(
        "SELECT placetype, COUNT(*) FROM spr GROUP BY placetype ORDER BY COUNT(*) DESC"
    ).fetchall():
        stats["placetypes"][pt] = cnt

    stats["total_spr"] = out.execute("SELECT COUNT(*) FROM spr").fetchone()[0]
    stats["total_names"] = out.execute("SELECT COUNT(*) FROM names").fetchone()[0]
    stats["total_geojson"] = out.execute("SELECT COUNT(*) FROM geojson").fetchone()[0]
    stats["size_mb"] = round(out_db.stat().st_size / (1024 * 1024), 2)
    out.close()
    return stats


def extract_geonames(us_zip: Path, out_tsv: Path) -> dict:
    if not us_zip.exists():
        return {"skipped": True}

    counts = {"CA": 0, "HI": 0}
    out_tsv.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(us_zip) as zf, out_tsv.open("w", encoding="utf-8") as fout:
        with zf.open("US.txt") as fin:
            for raw_line in fin:
                line = raw_line.decode("utf-8", errors="replace")
                parts = line.rstrip("\n").split("\t")
                if len(parts) < 15:
                    continue
                admin1 = parts[10]
                if admin1 in TARGET_STATES:
                    fout.write(line)
                    counts[admin1] += 1

    counts["total"] = counts["CA"] + counts["HI"]
    counts["size_mb"] = round(out_tsv.stat().st_size / (1024 * 1024), 2)
    return counts


def normalize_sf_eas(src_csv: Path, dst_csv: Path) -> int:
    """Normalize DataSF Enterprise Addressing System CSV to standard OpenAddresses CSV schema."""
    oa_fields = ["LON", "LAT", "NUMBER", "STREET", "UNIT", "CITY", "DISTRICT", "REGION", "POSTCODE"]
    count = 0
    with src_csv.open("r", encoding="utf-8", errors="replace", newline="") as fin, dst_csv.open(
        "w", encoding="utf-8", newline=""
    ) as fout:
        reader = csv.DictReader(fin)
        writer = csv.DictWriter(fout, fieldnames=oa_fields)
        writer.writeheader()
        for row in reader:
            lon = (row.get("Longitude") or row.get("longitude") or "").strip()
            lat = (row.get("Latitude") or row.get("latitude") or "").strip()
            num = (row.get("Address Number") or row.get("address_number") or "").strip()
            suffix = (row.get("Address Number Suffix") or "").strip()
            if suffix:
                num = f"{num}{suffix}"
            street = (row.get("Street Full Name") or "").strip()
            if not street:
                st_name = (row.get("Street Name") or row.get("street_name") or "").strip()
                st_type = (row.get("Street Type") or row.get("street_type") or "").strip()
                street = f"{st_name} {st_type}".strip()
            unit = (row.get("Unit Number") or row.get("unit_number") or "").strip()
            district = (row.get("nhood") or "San Francisco").strip()
            postcode = (row.get("ZIP Code") or row.get("zip_code") or "").strip()
            if not (lon and lat and num and street):
                continue
            writer.writerow(
                {
                    "LON": lon,
                    "LAT": lat,
                    "NUMBER": num,
                    "STREET": street,
                    "UNIT": unit,
                    "CITY": "San Francisco",
                    "DISTRICT": district,
                    "REGION": "CA",
                    "POSTCODE": postcode,
                }
            )
            count += 1
    return count


def extract_addresses(oa_dir: Path, out_dir: Path) -> dict:
    if not oa_dir.exists():
        return {"skipped": True}

    out_dir.mkdir(parents=True, exist_ok=True)
    summary: dict = {"files": {}, "total_rows": 0}

    sf_eas = oa_dir / "sf_eas.csv"
    if sf_eas.exists() and sf_eas.stat().st_size > 0:
        out_sf = out_dir / "us_ca_san_francisco.csv"
        n = normalize_sf_eas(sf_eas, out_sf)
        summary["files"][out_sf.name] = n
        summary["total_rows"] += n

    for zpath in sorted(oa_dir.rglob("*.zip")):
        with zipfile.ZipFile(zpath) as zf:
            for member in zf.namelist():
                if not member.endswith(".csv"):
                    continue
                lower = member.lower()
                if not (lower.startswith("us/ca/") or lower.startswith("us/hi/")):
                    continue
                out_file = out_dir / member.replace("/", "_")
                with zf.open(member) as fin, out_file.open("wb") as fout:
                    data = fin.read()
                    fout.write(data)
                lines = max(0, data.count(b"\n") - 1)
                summary["files"][out_file.name] = lines
                summary["total_rows"] += lines

    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description="Build California + Hawaii Pelias data subset")
    parser.add_argument("--raw-dir", type=Path, default=Path("data/raw"))
    parser.add_argument("--out-dir", type=Path, default=Path("data/subset"))
    args = parser.parse_args()

    args.out_dir.mkdir(parents=True, exist_ok=True)
    report: dict = {"states": sorted(TARGET_STATES)}

    wof_dbs = sorted(args.raw_dir.glob("whosonfirst-*.db"))
    if wof_dbs:
        report["wof"] = extract_wof(wof_dbs, args.out_dir / "wof.sqlite")
    else:
        report["wof"] = {"skipped": True}

    report["geonames"] = extract_geonames(
        args.raw_dir / "US.zip", args.out_dir / "geonames.tsv"
    )
    report["addresses"] = extract_addresses(
        args.raw_dir / "oa", args.out_dir / "oa"
    )

    stats_path = args.out_dir / "stats.json"
    stats_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("\n=== Subset Summary ===")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
