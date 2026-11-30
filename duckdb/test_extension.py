#!/usr/bin/env python3
"""End-to-end SQL integration test for texspace.duckdb_extension."""

import json
import sys
from pathlib import Path

import duckdb

ROOT = Path(__file__).resolve().parent.parent
EXT = ROOT / "target" / "release" / "texspace.duckdb_extension"
DB = str(ROOT / "data" / "global")

if not EXT.exists():
    raise SystemExit(f"Build extension first: python3 duckdb/build.py (missing {EXT})")

con = duckdb.connect(config={"allow_unsigned_extensions": "true"})
con.execute(f"LOAD '{EXT}'")

ver = con.execute("SELECT texspace_version()").fetchone()[0]
print("texspace_version():", ver)
assert ver

rows = con.execute(
    """
    WITH addrs(id, q) AS (
        VALUES
            (1, '10 Downing Street, London, SW1A 2AA'),
            (2, '4865 Mission St Apt 4B, San Francisco, CA 94112'),
            (3, 'Ermou 10, Athens'),
            (4, '100 Orchard Road, Singapore'),
            (5, '3077 GRANVILLE ST, Vancouver, BC V6H 3J9, Canada'),
            (6, NULL)
    )
    SELECT id, q, g.label, round(g.lat, 5) AS lat, round(g.lon, 5) AS lon,
           g.match_level, round(g.confidence, 3) AS conf, g.unit, g.apn
    FROM (
        SELECT id, q, texspace_geocode(?, q) AS g FROM addrs
    )
    ORDER BY id
    """,
    [DB],
).fetchall()

for r in rows:
    print(" ", r)

assert rows[0][2] and "Downing" in rows[0][2]
assert rows[1][7] == "Apt 4B"
assert rows[2][5] == "rooftop" and abs(rows[2][3] - 37.97595) < 0.01
assert rows[3][5] == "rooftop" and abs(rows[3][3] - 1.30061) < 0.01
assert rows[4][5] == "parcel" and rows[4][8] == "13068665"
assert rows[5][2] is None  # NULL input -> NULL struct

rev_json = json.loads(con.execute("SELECT texspace_reverse(?, 48.8566, 2.3522)", [DB]).fetchone()[0])
print("reverse Paris:", rev_json["results"][0]["label"], rev_json["results"][0]["match_level"])
assert rev_json["results"][0]["match_level"] == "parcel"

ip_json = json.loads(con.execute("SELECT texspace_geoip(?, '8.8.8.8')", [DB]).fetchone()[0])
print("geoip 8.8.8.8:", ip_json.get("country_code"), ip_json.get("asn"), ip_json.get("timezone"))
assert ip_json.get("country_code") == "US"

tz_json = json.loads(con.execute("SELECT texspace_timezone(?, 35.6762, 139.6503)", [DB]).fetchone()[0])
print("timezone Tokyo:", tz_json.get("tzid"), tz_json.get("abbreviation"))
assert tz_json.get("tzid") == "Asia/Tokyo"

print("ALL DUCKDB EXTENSION TESTS PASSED!")
