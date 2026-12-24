#!/usr/bin/env python3
"""
Benchmark offline sidecars & serverless `enrich` across SQLite and TXG v2:
  1. IANA Timezone (`data/global/tz.db` vs `data/txg_planet_v4/tz.txg`) + Python `zoneinfo` DST/offset checks
     on 120+ global points including border/DST/microzone/open-ocean edge cases.
  2. Static TXGL spatial joins (`us_states.txg` & `world_countries.txg`) + combined TXG `enrich`
     (parallel reverse + timezone + polygon layers + S2/H3/Geohash/Plus Code) on 120+ global & border points.
  3. Offline GeoIP (`data/global/geoip.db`) on representative public IPv4/IPv6 + private/bogon ranges.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

if __package__:
    from .benchmark_evidence import start_run
    from .eval_scorecard import evaluate_floors
else:
    from benchmark_evidence import start_run
    from eval_scorecard import evaluate_floors

# Winter & Summer 2026 UTC timestamps for DST offset verification
TS_WINTER = int(datetime(2026, 1, 15, 12, 0, 0, tzinfo=timezone.utc).timestamp())
TS_SUMMER = int(datetime(2026, 7, 15, 12, 0, 0, tzinfo=timezone.utc).timestamp())

# Country name normalization for TXGL world_countries matching (English + native Overture names.primary)
COUNTRY_ALIASES = {
    "US": {"united states", "united states of america", "usa"},
    "CA": {"canada"},
    "FR": {"france"},
    "NL": {"netherlands", "the netherlands", "nederland"},
    "ES": {"spain", "españa"},
    "GB": {"united kingdom", "great britain", "uk"},
    "AU": {"australia"},
    "BR": {"brazil", "brasil"},
    "TW": {"taiwan", "臺灣", "台灣", "中華民國"},
    "JP": {"japan", "日本"},
    "DE": {"germany", "deutschland"},
    "IT": {"italy", "italia"},
    "ZA": {"south africa"},
    "LS": {"lesotho"},
    "VA": {
        "vatican city",
        "holy see",
        "vatican",
        "città del vaticano",
        "status civitatis vaticanae",
        "civitas vaticana - città del vaticano",
    },
    "SM": {"san marino"},
    "SG": {"singapore"},
    "RU": {"russia", "russian federation", "россия"},
    "CN": {"china", "中国", "中华人民共和国"},
    "IN": {"india", "भारत"},
    "NP": {"nepal", "नेपाल"},
    "NZ": {"new zealand", "aotearoa"},
}


def pct(num: int, den: int) -> str:
    return f"{(100.0 * num / den):.1f}%" if den > 0 else "n/a"


def percentile(vals: list[float], p: float) -> float:
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def curated_tz_edge_cases() -> list[dict[str, Any]]:
    """Curated tricky timezone & border coordinates (including half/quarter-hour offsets, enclaves, oceans)."""
    rows = [
        ("phoenix_no_dst", 33.4484, -112.0740, {"America/Phoenix"}, "US", "Arizona"),
        ("navajo_nation_dst", 35.6697, -109.0510, {"America/Denver"}, "US", "Arizona"),
        ("hopi_enclave_no_dst", 35.8756, -110.4220, {"America/Phoenix"}, "US", "Arizona"),
        ("indiana_indy", 39.7684, -86.1581, {"America/Indiana/Indianapolis"}, "US", "Indiana"),
        ("indiana_gary", 41.5934, -87.3464, {"America/Chicago"}, "US", "Indiana"),
        ("saskatchewan_no_dst", 50.4452, -104.6189, {"America/Regina"}, "CA", None),
        ("newfoundland_half_hr", 47.5615, -52.7126, {"America/St_Johns"}, "CA", None),
        ("hawaii_no_dst", 21.3069, -157.8583, {"Pacific/Honolulu"}, "US", "Hawaii"),
        ("anchorage_ak", 61.2181, -149.9003, {"America/Anchorage"}, "US", "Alaska"),
        ("dc_enclave", 38.8977, -77.0365, {"America/New_York"}, "US", "District of Columbia"),
        ("four_corners_ut", 37.0050, -109.0550, {"America/Denver"}, "US", "Utah"),
        ("four_corners_co", 37.0050, -109.0350, {"America/Denver"}, "US", "Colorado"),
        ("four_corners_nm", 36.9900, -109.0350, {"America/Denver"}, "US", "New Mexico"),
        ("nepal_quarter_hr", 27.7172, 85.3240, {"Asia/Kathmandu"}, "NP", None),
        ("india_half_hr", 28.6139, 77.2090, {"Asia/Kolkata"}, "IN", None),
        ("adelaide_half_hr", -34.9285, 138.6007, {"Australia/Adelaide"}, "AU", None),
        ("lord_howe_half_dst", -31.5553, 159.0821, {"Australia/Lord_Howe"}, "AU", None),
        ("chatham_quarter_hr", -43.9535, -176.5406, {"Pacific/Chatham"}, "NZ", None),
        ("tokyo_no_dst", 35.6812, 139.7671, {"Asia/Tokyo"}, "JP", None),
        ("beijing_china", 39.9042, 116.4074, {"Asia/Shanghai"}, "CN", None),
        ("urumqi_xinjiang", 43.8256, 87.6168, {"Asia/Urumqi", "Asia/Shanghai"}, "CN", None),
        ("singapore_citystate", 1.2834, 103.8607, {"Asia/Singapore"}, "SG", None),
        ("kaliningrad_exclave", 54.7104, 20.4522, {"Europe/Kaliningrad"}, "RU", None),
        ("london_uk", 51.5034, -0.1276, {"Europe/London"}, "GB", None),
        ("berlin_de", 52.5163, 13.3777, {"Europe/Berlin"}, "DE", None),
        ("vatican_enclave", 41.9029, 12.4534, {"Europe/Vatican", "Europe/Rome"}, "VA", None),
        ("san_marino_enclave", 43.9356, 12.4473, {"Europe/San_Marino"}, "SM", None),
        ("lesotho_enclave", -29.3151, 27.4869, {"Africa/Maseru"}, "LS", None),
        ("johannesburg_za", -26.2041, 28.0473, {"Africa/Johannesburg"}, "ZA", None),
        ("ocean_mid_atlantic", 30.0, -45.0, {"Etc/GMT+3"}, "OCEAN", None),
        ("ocean_mid_pacific", 0.0, -150.0, {"Etc/GMT+10"}, "OCEAN", None),
        ("ocean_indian", -20.0, 75.0, {"Etc/GMT-5"}, "OCEAN", None),
        ("ocean_dateline_west", 10.0, 179.0, {"Etc/GMT-12"}, "OCEAN", None),
        ("ocean_dateline_east", 10.0, -179.0, {"Etc/GMT+12"}, "OCEAN", None),
    ]
    return [
        {
            "id": name,
            "lat": lat,
            "lon": lon,
            "expected_tzs": tzs,
            "expected_country": cc,
            "expected_us_state": st,
        }
        for name, lat, lon, tzs, cc, st in rows
    ]


def sample_holdout_points(holdout_path: Path, per_cat: int = 8) -> list[dict[str, Any]]:
    if not holdout_path.is_file():
        return []
    d = json.loads(holdout_path.read_text())
    by_cat: dict[str, list[dict[str, Any]]] = {}
    for q in d.get("queries", []):
        by_cat.setdefault(q["category"], []).append(q)
    out = []
    state_map = {"US-NY": "New York", "US-TX": "Texas", "US-CA": "California"}
    for cat, items in sorted(by_cat.items()):
        for q in items[:per_cat]:
            reg = q.get("region", "")
            cc = reg.split("-")[0] if "-" in reg else reg
            out.append({
                "id": q["id"],
                "lat": q["expected_lat"],
                "lon": q["expected_lon"],
                "expected_tzs": None,
                "expected_country": cc,
                "expected_us_state": state_map.get(reg),
            })
    return out


def eval_timezone_pair(bin_path: Path, sqlite_db: Path, txg_db: Path, pt: dict[str, Any]) -> dict[str, Any]:
    lat, lon = pt["lat"], pt["lon"]
    res_out: dict[str, Any] = {"id": pt["id"]}

    # SQLite winter + summer
    for label, ts in [("winter", TS_WINTER), ("summer", TS_SUMMER)]:
        t0 = time.perf_counter()
        p = subprocess.run(
            [str(bin_path), "timezone", "--db", str(sqlite_db), "--lat", str(lat), "--lon", str(lon), "--timestamp", str(ts), "--json"],
            capture_output=True, text=True, timeout=15,
        )
        ms = (time.perf_counter() - t0) * 1000.0
        res_out[f"sqlite_{label}_ms"] = ms
        if p.returncode == 0 and p.stdout.strip():
            res_out[f"sqlite_{label}"] = json.loads(p.stdout)

    # TXG timezone (via --mode timezone)
    t0 = time.perf_counter()
    p = subprocess.run(
        [str(bin_path), "txg", "--txg", str(txg_db), "--mode", "timezone", "--lat", str(lat), "--lon", str(lon), "--json"],
        capture_output=True, text=True, timeout=15,
    )
    res_out["txg_ms"] = (time.perf_counter() - t0) * 1000.0
    if p.returncode == 0 and p.stdout.strip():
        res_out["txg"] = json.loads(p.stdout)

    return res_out


def eval_enrich_point(bin_path: Path, txg_db: Path, pt: dict[str, Any]) -> dict[str, Any]:
    t0 = time.perf_counter()
    p = subprocess.run(
        [
            str(bin_path), "txg", "--txg", str(txg_db),
            "--mode", "enrich",
            "--lat", str(pt["lat"]), "--lon", str(pt["lon"]),
            "--layers", "layers/us_states.txg,layers/world_countries.txg",
            "--spatial", "--json",
        ],
        capture_output=True, text=True, timeout=20,
    )
    ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0 or not p.stdout.strip():
        return {"id": pt["id"], "ok": False, "ms": ms, "error": p.stderr.strip()}
    return {"id": pt["id"], "ok": True, "ms": ms, "data": json.loads(p.stdout)}


def eval_geoip(bin_path: Path, sqlite_db: Path) -> dict[str, Any]:
    cases = [
        ("8.8.8.8", "US", False),
        ("8.8.4.4", "US", False),
        ("1.1.1.1", None, False),           # anycast AP/US/AU — verify found + ASN 13335
        ("9.9.9.9", None, False),           # Quad9 anycast
        ("208.67.222.222", "US", False),    # OpenDNS
        ("2001:4860:4860::8888", "US", False),  # Google IPv6
        ("2606:4700:4700::1111", None, False),  # Cloudflare IPv6
        ("212.58.244.22", "GB", False),     # BBC UK
        ("193.0.6.139", "NL", False),       # RIPE NCC NL
        ("213.186.33.5", "FR", False),      # OVH FR
        ("88.198.24.108", "DE", False),     # Hetzner DE
        ("202.232.2.1", "JP", False),       # IIJ JP
        ("203.2.218.214", "AU", False),     # ABC AU
        ("200.160.2.3", "BR", False),       # NIC.br BR
        ("196.216.2.1", "MU", False),       # AFRINIC (or ZA/MU)
        ("127.0.0.1", None, True),          # loopback private
        ("10.0.0.1", None, True),           # RFC1918 private
        ("192.168.1.1", None, True),        # RFC1918 private
        ("172.16.0.1", None, True),         # RFC1918 private
        ("::1", None, True),                # IPv6 loopback
    ]
    ips = [ip for ip, _, _ in cases]
    t0 = time.perf_counter()
    p = subprocess.run(
        [str(bin_path), "geoip", "--db", str(sqlite_db), "--json"] + ips,
        capture_output=True, text=True, timeout=20,
    )
    total_ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode != 0:
        return {"ok": False, "error": p.stderr.strip()}
    recs = {}
    for line in p.stdout.splitlines():
        line = line.strip()
        if line:
            j = json.loads(line)
            recs[j["ip"]] = j

    pub_tot = pub_found = pub_asn = cc_tot = cc_ok = priv_tot = priv_ok = 0
    latencies = []
    mismatches = []
    for ip, exp_cc, exp_priv in cases:
        r = recs.get(ip)
        if not r:
            mismatches.append((ip, "missing"))
            continue
        latencies.append(float(r.get("total_ms", 0.0)))
        if exp_priv:
            priv_tot += 1
            if r.get("is_private"):
                priv_ok += 1
            else:
                mismatches.append((ip, f"expected private, got {r.get('network_type')}"))
        else:
            pub_tot += 1
            if r.get("found"):
                pub_found += 1
            if r.get("asn"):
                pub_asn += 1
            if exp_cc:
                cc_tot += 1
                if r.get("country_code") == exp_cc:
                    cc_ok += 1
                else:
                    mismatches.append((ip, f"expected {exp_cc}, got {r.get('country_code')}"))

    return {
        "ok": True,
        "total": len(cases),
        "pub_found": (pub_found, pub_tot),
        "pub_asn": (pub_asn, pub_tot),
        "cc_match": (cc_ok, cc_tot),
        "priv_ok": (priv_ok, priv_tot),
        "p50_ms": round(percentile(latencies, 50), 3),
        "p95_ms": round(percentile(latencies, 95), 3),
        "wall_ms": round(total_ms, 1),
        "mismatches": mismatches,
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Benchmark IANA timezone, TXGL spatial joins, enrich, and GeoIP")
    ap.add_argument("--bin", type=Path, default=Path("./target/release/texspace"))
    ap.add_argument("--sqlite-db", type=Path, default=Path("data/global"))
    ap.add_argument("--txg-db", type=Path, default=Path("data/txg_planet_v4"))
    ap.add_argument("--holdout", type=Path, default=Path("eval/third_party_global_holdout.json"))
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--report", type=Path, default=Path("eval/enrich_sidecars_report.md"))
    ap.add_argument("--check-monthly", action="store_true",
                    help="Check rebuilt timezone and GeoIP files without writing a full planet report")
    args = ap.parse_args()
    if not args.check_monthly:
        record_success = start_run(args.report, args.txg_db, args.bin)

    edge_pts = curated_tz_edge_cases()
    hold_pts = sample_holdout_points(args.holdout, per_cat=8)
    all_pts = edge_pts + hold_pts

    # 1. Timezone evaluation (parallel)
    tz_results: dict[str, dict[str, Any]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = {pool.submit(eval_timezone_pair, args.bin, args.sqlite_db, args.txg_db, pt): pt for pt in all_pts}
        for fut in concurrent.futures.as_completed(futs):
            r = fut.result()
            tz_results[r["id"]] = r

    tz_edge_ok_sql = tz_edge_ok_txg = tz_edge_tot = 0
    tz_parity_ok = tz_parity_tot = 0
    tz_offset_ok = tz_offset_tot = 0
    tz_edge_misses = []
    tz_parity_diffs = []
    sql_tz_ms = []
    txg_tz_ms = []

    for pt in all_pts:
        r = tz_results[pt["id"]]
        sw = r.get("sqlite_winter")
        ss = r.get("sqlite_summer")
        tx = r.get("txg")
        if sw:
            sql_tz_ms.append(float(sw.get("total_ms", r.get("sqlite_winter_ms", 0.0))))
        if "txg_ms" in r:
            txg_tz_ms.append(r["txg_ms"])

        s_tz = sw.get("tzid") if sw else None
        t_tz = tx.get("tzid") if tx else None

        if s_tz and t_tz:
            tz_parity_tot += 1
            if s_tz == t_tz:
                tz_parity_ok += 1
            else:
                tz_parity_diffs.append((pt["id"], s_tz, t_tz))

        if pt["expected_tzs"] is not None:
            tz_edge_tot += 1
            if s_tz in pt["expected_tzs"]:
                tz_edge_ok_sql += 1
            else:
                tz_edge_misses.append((pt["id"], "sqlite", sorted(pt["expected_tzs"]), s_tz))
            if t_tz in pt["expected_tzs"]:
                tz_edge_ok_txg += 1
            else:
                tz_edge_misses.append((pt["id"], "txg", sorted(pt["expected_tzs"]), t_tz))

        # Verify winter & summer UTC offsets against Python stdlib ZoneInfo
        for label, rec, ts in [("winter", sw, TS_WINTER), ("summer", ss, TS_SUMMER)]:
            if rec and rec.get("tzid"):
                try:
                    zi = ZoneInfo(rec["tzid"])
                    dt = datetime.fromtimestamp(ts, tz=zi)
                    exp_off = int(dt.utcoffset().total_seconds())
                    tz_offset_tot += 1
                    if int(rec["utc_offset_secs"]) == exp_off:
                        tz_offset_ok += 1
                except Exception:
                    pass

    if args.check_monthly:
        # Only these two tracked metrics depend on the refreshed databases.
        # The workflow packs a temporary tz.txg from the same tz.db.
        metrics = json.loads(Path("eval/benchmark_floors.json").read_text())["metrics"]
        observed = {
            "sidecar_tz_txg_accuracy_pct": 100 * tz_edge_ok_txg / tz_edge_tot if tz_edge_tot else None,
            "sidecar_tz_parity_pct": 100 * tz_parity_ok / tz_parity_tot if tz_parity_tot else None,
        }
        errors, _ = evaluate_floors({"metrics": {k: metrics[k] for k in observed}}, observed)
        if any("txg" not in r or "sqlite_winter" not in r for r in tz_results.values()):
            errors.append("Incomplete timezone evaluation")
        geoip = eval_geoip(args.bin, args.sqlite_db)
        if not geoip.get("ok") or not geoip["pub_found"][0] or geoip["priv_ok"][0] != geoip["priv_ok"][1]:
            errors.append("Offline GeoIP validation failed")
        if errors:
            raise SystemExit("\n".join(errors))
        print(f"Monthly timezone checks passed ({tz_edge_tot} edge cases, {tz_parity_tot} pairs). "
              f"GeoIP checked {geoip['total']} inputs.")
        return

    # 2. TXGL Spatial Join + Combined Enrich evaluation (parallel)
    enr_results: dict[str, dict[str, Any]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
        futs = {pool.submit(eval_enrich_point, args.bin, args.txg_db, pt): pt for pt in all_pts}
        for fut in concurrent.futures.as_completed(futs):
            r = fut.result()
            enr_results[r["id"]] = r

    country_tot = country_ok = 0
    state_tot = state_ok = 0
    ocean_tot = ocean_ok = 0
    spatial_grid_ok = 0
    enr_latencies = []
    layer_misses = []

    for pt in all_pts:
        r = enr_results[pt["id"]]
        enr_latencies.append(r["ms"])
        if not r.get("ok"):
            layer_misses.append((pt["id"], "enrich_error", r.get("error")))
            continue
        data = r["data"]
        sp = data.get("spatial") or {}
        if sp.get("s2_l13") and sp.get("h3_r9") and sp.get("geohash_8") and sp.get("plus_code"):
            spatial_grid_ok += 1
        layers = data.get("layers") or {}
        wc = layers.get("world_countries") or []
        us = layers.get("us_states") or []
        wc_names = {(x.get("id") or (x.get("properties") or {}).get("name") or "").lower() for x in wc}
        us_names = {(x.get("id") or (x.get("properties") or {}).get("name") or "").lower() for x in us}

        cc = pt["expected_country"]
        if cc == "OCEAN":
            ocean_tot += 1
            if not wc and not us:
                ocean_ok += 1
            else:
                layer_misses.append((pt["id"], "ocean_false_poly", f"wc={wc_names}, us={us_names}"))
        elif cc in COUNTRY_ALIASES:
            country_tot += 1
            if wc_names & COUNTRY_ALIASES[cc]:
                country_ok += 1
            else:
                layer_misses.append((pt["id"], f"country={cc}", f"got={sorted(wc_names)}"))

        if pt["expected_us_state"]:
            state_tot += 1
            if pt["expected_us_state"].lower() in us_names:
                state_ok += 1
            else:
                layer_misses.append((pt["id"], f"state={pt['expected_us_state']}", f"got={sorted(us_names)}"))

    # 3. GeoIP evaluation
    geoip_res = eval_geoip(args.bin, args.sqlite_db)

    lines = [
        "# Sidecars & Serverless `enrich` Benchmark (Timezone, TXGL Spatial Joins, GeoIP)",
        "",
        f"- **Coordinates evaluated:** {len(all_pts)} ({len(edge_pts)} curated border/DST/enclave/ocean edge cases + {len(hold_pts)} global holdout points across 9 countries)",
        "",
        "## 1. IANA Timezone (`tz.db` SQLite vs `tz.txg` Serverless)",
        "",
        "| Metric | Result |",
        "|---|---:|",
        f"| Curated edge-case TZID accuracy (`tz.db` SQLite) | **{pct(tz_edge_ok_sql, tz_edge_tot)}** ({tz_edge_ok_sql}/{tz_edge_tot}) |",
        f"| Curated edge-case TZID accuracy (`tz.txg` TXG v2) | **{pct(tz_edge_ok_txg, tz_edge_tot)}** ({tz_edge_ok_txg}/{tz_edge_tot}) |",
        f"| SQLite vs TXG v2 exact TZID parity (all {tz_parity_tot} pts) | **{pct(tz_parity_ok, tz_parity_tot)}** ({tz_parity_ok}/{tz_parity_tot}) |",
        f"| Python `zoneinfo` UTC/DST offset exact match (winter + summer) | **{pct(tz_offset_ok, tz_offset_tot)}** ({tz_offset_ok}/{tz_offset_tot}) |",
        f"| SQLite `tz.db` internal latency p50 / p95 | **{percentile(sql_tz_ms, 50):.3f} ms** / {percentile(sql_tz_ms, 95):.3f} ms |",
        f"| TXG `tz.txg` cold CLI latency p50 / p95 | **{percentile(txg_tz_ms, 50):.1f} ms** / {percentile(txg_tz_ms, 95):.1f} ms |",
    ]
    if tz_edge_misses:
        lines.append("")
        lines.append("Timezone edge-case mismatches:")
        for m in tz_edge_misses[:12]:
            lines.append(f"- `{m[0]}` ({m[1]}): expected `{m[2]}`, got `{m[3]}`")
    if tz_parity_diffs:
        lines.append("")
        lines.append("SQLite vs TXG timezone diffs:")
        for d in tz_parity_diffs[:12]:
            lines.append(f"- `{d[0]}`: sqlite=`{d[1]}` vs txg=`{d[2]}`")

    lines += [
        "",
        "## 2. Serverless `TXGL` Spatial Joins & Combined `enrich`",
        "",
        "| Metric | Result |",
        "|---|---:|",
        f"| `world_countries.txg` exact country match | **{pct(country_ok, country_tot)}** ({country_ok}/{country_tot}) |",
        f"| `us_states.txg` exact US state/DC match | **{pct(state_ok, state_tot)}** ({state_ok}/{state_tot}) |",
        f"| Open-ocean zero false polygon match | **{pct(ocean_ok, ocean_tot)}** ({ocean_ok}/{ocean_tot}) |",
        f"| Spatial grid encodings (S2 + H3 + Geohash + Plus Code) | **{pct(spatial_grid_ok, len(all_pts))}** ({spatial_grid_ok}/{len(all_pts)}) |",
        f"| Combined `enrich` cold CLI latency p50 / p95 | **{percentile(enr_latencies, 50):.1f} ms** / {percentile(enr_latencies, 95):.1f} ms |",
    ]
    if layer_misses:
        lines.append("")
        lines.append("Spatial join mismatches:")
        for m in layer_misses[:15]:
            lines.append(f"- `{m[0]}`: expected `{m[1]}`, `{m[2]}`")

    lines += [
        "",
        "## 3. Offline GeoIP (`geoip.db`)",
        "",
    ]
    if geoip_res.get("ok"):
        pf, ptot = geoip_res["pub_found"]
        pa, _ = geoip_res["pub_asn"]
        cc_ok_g, cc_tot_g = geoip_res["cc_match"]
        pr_ok, pr_tot = geoip_res["priv_ok"]
        lines += [
            "| Metric | Result |",
            "|---|---:|",
            f"| Public IPv4/IPv6 found | **{pct(pf, ptot)}** ({pf}/{ptot}) |",
            f"| Public ASN populated | **{pct(pa, ptot)}** ({pa}/{ptot}) |",
            f"| Fixed-country IP accuracy | **{pct(cc_ok_g, cc_tot_g)}** ({cc_ok_g}/{cc_tot_g}) |",
            f"| Private/loopback bogon detection | **{pct(pr_ok, pr_tot)}** ({pr_ok}/{pr_tot}) |",
            f"| Internal lookup latency p50 / p95 | **{geoip_res['p50_ms']} ms** / {geoip_res['p95_ms']} ms |",
        ]
        if geoip_res["mismatches"]:
            lines.append("")
            lines.append("GeoIP mismatches:")
            for ip, msg in geoip_res["mismatches"]:
                lines.append(f"- `{ip}`: {msg}")
    else:
        lines.append(f"- Error: {geoip_res.get('error')}")

    md = "\n".join(lines) + "\n"
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(md)
    record_success()
    print(md)
    print(f"Saved report to {args.report}", file=sys.stderr)


if __name__ == "__main__":
    main()
