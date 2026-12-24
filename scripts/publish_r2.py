#!/usr/bin/env python3
"""Package and upload pre-built texspace planet shards to Cloudflare R2 (or any S3-compatible CDN).

Compresses `router.db`, all shard `core.db` files, and optional Tier-2.5 `buildings.db` sidecars
with `zstd`, generates a SHA-256 verified `manifest.json` with regional presets (`us_ca`, `us`,
`eu`, `apac`, `americas`, `planet`), and uploads in parallel via `aws s3 cp`.

Credentials are read from `.env` or environment variables:
  R2_ENDPOINT, R2_BUCKET, R2_PUBLIC_URL, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import time
from pathlib import Path

if __package__:
    from .benchmark_evidence import RECEIPT, check_staged_packs, sha256_file
else:
    from benchmark_evidence import RECEIPT, check_staged_packs, sha256_file

ROOT = Path(__file__).resolve().parent.parent
SHARDS_MANIFEST = ROOT / "config" / "global_shards.json"


def load_dotenv(path: Path) -> None:
    if not path.exists():
        return
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip().strip('"').strip("'")
        os.environ.setdefault(k, v)


def compress_one(src: Path, dst: Path, level: int, force: bool) -> dict:
    dst.parent.mkdir(parents=True, exist_ok=True)
    raw_size = src.stat().st_size
    if force or not dst.exists() or dst.stat().st_mtime < src.stat().st_mtime:
        tmp = dst.with_suffix(dst.suffix + ".tmp")
        subprocess.run(
            ["zstd", f"-{level}", "-T2", "-f", "-q", str(src), "-o", str(tmp)],
            check=True,
        )
        tmp.replace(dst)
    comp_size = dst.stat().st_size
    digest = sha256_file(dst)
    return {
        "raw_bytes": raw_size,
        "compressed_bytes": comp_size,
        "sha256": digest,
    }


def upload_one(
    local_path: Path,
    bucket: str,
    key: str,
    endpoint: str,
    cache_control: str,
    content_type: str,
    env: dict[str, str],
    checksum: str | None = None,
    force: bool = False,
) -> tuple[str, int, bool]:
    local_size = local_path.stat().st_size
    if checksum and not force:
        chk = subprocess.run(
            [
                "aws",
                "s3api",
                "head-object",
                "--bucket",
                bucket,
                "--key",
                key,
                "--endpoint-url",
                endpoint,
                "--query",
                "Metadata.sha256",
                "--output",
                "text",
            ],
            env=env,
            capture_output=True,
            text=True,
        )
        if chk.returncode == 0 and chk.stdout.strip() == checksum:
            return key, 0, True

    subprocess.run(
        [
            "aws",
            "s3",
            "cp",
            str(local_path),
            f"s3://{bucket}/{key}",
            "--endpoint-url",
            endpoint,
            "--cache-control",
            cache_control,
            *(["--metadata", f"sha256={checksum}"] if checksum else []),
            "--content-type",
            content_type,
            "--only-show-errors",
        ],
        env=env,
        check=True,
    )
    return key, local_size, False


def build_presets(shard_ids: list[str]) -> dict[str, list[str]]:
    s = sorted(shard_ids)
    eu_prefixes = (
        "gb_", "ie_", "de_", "fr_", "nl_", "be_", "ch_", "at_", "it_", "es_",
        "pl_", "dk_", "se_", "cz_", "eu_", "ru_",
    )
    apac_prefixes = ("jp_", "kr_", "tw_", "sg_", "au_", "nz_", "cn_", "in_", "sea_", "asia_")
    americas_prefixes = ("us_", "ca_", "mx_", "br_", "co_", "ar_", "latam_")
    return {
        "us_ca": [x for x in s if x == "us_ca"],
        "us_hi": [x for x in s if x == "us_hi"],
        "us_ny": [x for x in s if x == "us_ny"],
        "gb": [x for x in s if x.startswith("gb_")],
        "us": [x for x in s if x.startswith("us_")],
        "eu": [x for x in s if x.startswith(eu_prefixes)],
        "apac": [x for x in s if x.startswith(apac_prefixes)],
        "americas": [x for x in s if x.startswith(americas_prefixes)],
        "planet": s,
    }


def main() -> None:
    load_dotenv(ROOT / ".env")
    parser = argparse.ArgumentParser(description="Compress & publish texspace shards to Cloudflare R2")
    parser.add_argument("--dir", type=Path, default=ROOT / "data/global")
    parser.add_argument("--release", type=str, default="v2026.11")
    parser.add_argument("--stage-dir", type=Path, default=None)
    parser.add_argument("--zstd-level", type=int, default=6, help="zstd compression level (default: 6)")
    parser.add_argument("--compress-workers", type=int, default=8)
    parser.add_argument("--upload-workers", type=int, default=12)
    parser.add_argument("--include-buildings", action="store_true", default=True)
    parser.add_argument("--no-buildings", dest="include_buildings", action="store_false")
    parser.add_argument("--include-parcels", action="store_true", default=True)
    parser.add_argument("--no-parcels", dest="include_parcels", action="store_false")
    parser.add_argument("--include-geoip", action="store_true", default=True)
    parser.add_argument("--no-geoip", dest="include_geoip", action="store_false")
    parser.add_argument("--include-tz", action="store_true", default=True)
    parser.add_argument("--no-tz", dest="include_tz", action="store_false")
    parser.add_argument("--only-shards", type=str, default="", help="Optional comma-separated subset of shards")
    parser.add_argument("--skip-router", action="store_true")
    parser.add_argument("--compress-only", action="store_true")
    parser.add_argument("--upload-only", action="store_true", help="Verify and upload already compressed .zst files in stage_dir")
    parser.add_argument("--force", action="store_true")
    parser.add_argument(
        "--base-manifest",
        type=Path,
        default=None,
        help="Existing manifest.json to preserve unchanged sidecar entries (buildings/parcels/geoip/tz) when skipping them",
    )
    args = parser.parse_args()

    stage_dir = args.stage_dir or (args.dir / "staging" / f"release_{args.release}")
    stage_dir.mkdir(parents=True, exist_ok=True)

    bucket = os.environ.get("R2_BUCKET", "texspace-shards")
    endpoint = os.environ.get("R2_ENDPOINT", "")
    public_url = os.environ.get("R2_PUBLIC_URL", "").rstrip("/")

    cfg = json.loads(SHARDS_MANIFEST.read_text())
    bbox_by_id = {s["id"]: s["bbox"] for s in cfg["shards"]}

    shards_root = args.dir / "shards"
    all_shard_ids = sorted(
        d.name for d in shards_root.iterdir() if d.is_dir() and (d / "core.db").exists()
    )
    if args.only_shards.strip():
        wanted = {x.strip() for x in args.only_shards.split(",") if x.strip()}
        target_ids = [sid for sid in all_shard_ids if sid in wanted]
    else:
        target_ids = all_shard_ids

    # Build compression job list
    jobs: list[tuple[str, Path, Path]] = []
    router_src = args.dir / "router.db"
    if not args.skip_router and router_src.exists():
        jobs.append(("router.db.zst", router_src, stage_dir / "router.db.zst"))
    geoip_src = args.dir / "geoip.db"
    if args.include_geoip and geoip_src.exists() and geoip_src.stat().st_size > 4096:
        jobs.append(("geoip.db.zst", geoip_src, stage_dir / "geoip.db.zst"))
    tz_src = args.dir / "tz.db"
    if args.include_tz and tz_src.exists() and tz_src.stat().st_size > 4096:
        jobs.append(("tz.db.zst", tz_src, stage_dir / "tz.db.zst"))

    for sid in target_ids:
        core_src = shards_root / sid / "core.db"
        jobs.append((f"shards/{sid}/core.db.zst", core_src, stage_dir / "shards" / sid / "core.db.zst"))
        bldg_src = shards_root / sid / "buildings.db"
        if args.include_buildings and bldg_src.exists() and bldg_src.stat().st_size > 4096:
            jobs.append(
                (
                    f"shards/{sid}/buildings.db.zst",
                    bldg_src,
                    stage_dir / "shards" / sid / "buildings.db.zst",
                )
            )
        parcel_src = shards_root / sid / "parcels.db"
        if args.include_parcels and parcel_src.exists() and parcel_src.stat().st_size > 4096:
            jobs.append(
                (
                    f"shards/{sid}/parcels.db.zst",
                    parcel_src,
                    stage_dir / "shards" / sid / "parcels.db.zst",
                )
            )

    manifest_path = stage_dir / "manifest.json"
    if args.upload_only:
        if not manifest_path.exists():
            raise SystemExit(f"Missing {manifest_path}; run with --compress-only first")
        print(f"[r2] reusing existing compressed artifacts and {manifest_path} ({len(jobs)} files)", flush=True)
    else:
        t0 = time.perf_counter()
        print(
            f"[r2] compressing {len(jobs)} artifacts (level={args.zstd_level}, workers={args.compress_workers})...",
            flush=True,
        )
        meta_by_rel: dict[str, dict] = {}
        with concurrent.futures.ThreadPoolExecutor(max_workers=args.compress_workers) as pool:
            futs = {
                pool.submit(compress_one, src, dst, args.zstd_level, args.force): (rel, dst)
                for rel, src, dst in jobs
            }
            done = 0
            for fut in concurrent.futures.as_completed(futs):
                rel, _ = futs[fut]
                info = fut.result()
                meta_by_rel[rel] = info
                done += 1
                if done % 25 == 0 or done == len(jobs):
                    print(f"  compressed {done}/{len(jobs)} ({time.perf_counter()-t0:.1f}s)", flush=True)

        total_raw = sum(v["raw_bytes"] for v in meta_by_rel.values())
        total_comp = sum(v["compressed_bytes"] for v in meta_by_rel.values())
        print(
            f"[r2] compressed {len(jobs)} files: {total_raw/1e9:.2f} GB -> {total_comp/1e9:.2f} GB "
            f"({total_raw/max(total_comp,1):.2f}x ratio) in {time.perf_counter()-t0:.1f}s",
            flush=True,
        )

        base_manifest = json.loads(args.base_manifest.read_text()) if args.base_manifest and args.base_manifest.exists() else {}
        base_shards = base_manifest.get("shards", {})

        manifest: dict = {
            "schema_version": 1,
            "release": args.release,
            "benchmark_sha256": sha256_file(ROOT / RECEIPT),
            "license": "ODbL-1.0 AND CDLA-Permissive-2.0 AND CC0-1.0 AND CC-BY-4.0 AND Licence-Ouverte-2.0",
            "mirrors": [f"{public_url}/{args.release}"] if public_url else [],
            "presets": build_presets(target_ids),
            "router": base_manifest.get("router"),
            "geoip": base_manifest.get("geoip"),
            "tz": base_manifest.get("tz"),
            "shards": {},
        }
        if "router.db.zst" in meta_by_rel:
            manifest["router"] = {"path": "router.db.zst", **meta_by_rel["router.db.zst"]}
        if "geoip.db.zst" in meta_by_rel:
            manifest["geoip"] = {"path": "geoip.db.zst", **meta_by_rel["geoip.db.zst"]}
        if "tz.db.zst" in meta_by_rel:
            manifest["tz"] = {"path": "tz.db.zst", **meta_by_rel["tz.db.zst"]}

        for sid in target_ids:
            base_ent = base_shards.get(sid, {})
            entry: dict = {
                "bbox": bbox_by_id.get(sid, []),
                "core": {"path": f"shards/{sid}/core.db.zst", **meta_by_rel[f"shards/{sid}/core.db.zst"]},
            }
            bkey = f"shards/{sid}/buildings.db.zst"
            if bkey in meta_by_rel:
                entry["buildings"] = {"path": bkey, **meta_by_rel[bkey]}
            elif "buildings" in base_ent:
                entry["buildings"] = base_ent["buildings"]
            pkey = f"shards/{sid}/parcels.db.zst"
            if pkey in meta_by_rel:
                entry["parcels"] = {"path": pkey, **meta_by_rel[pkey]}
            elif "parcels" in base_ent:
                entry["parcels"] = base_ent["parcels"]
            manifest["shards"][sid] = entry

        manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
        print(f"[r2] wrote {manifest_path}", flush=True)

    if args.compress_only:
        return

    subprocess.run(
        [sys.executable, "scripts/eval_scorecard.py", "--check", "--require-evidence", "--base-ref", "origin/main"],
        cwd=ROOT, check=True,
    )

    checksums = check_staged_packs(json.loads(manifest_path.read_text()), args.release,
                                   {rel: dst for rel, _, dst in jobs})
    if not endpoint or not os.environ.get("R2_ACCESS_KEY_ID") or not os.environ.get("R2_SECRET_ACCESS_KEY"):
        raise SystemExit("Missing R2_ENDPOINT / R2_ACCESS_KEY_ID / R2_SECRET_ACCESS_KEY in .env or env")

    aws_env = os.environ.copy()
    aws_env["AWS_ACCESS_KEY_ID"] = os.environ["R2_ACCESS_KEY_ID"]
    aws_env["AWS_SECRET_ACCESS_KEY"] = os.environ["R2_SECRET_ACCESS_KEY"]
    aws_env["AWS_DEFAULT_REGION"] = "auto"

    t_up = time.perf_counter()
    print(f"[r2] uploading {len(jobs)} blobs + manifest.json to s3://{bucket}/{args.release}/ ...", flush=True)
    uploaded_bytes = 0
    skipped = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.upload_workers) as pool:
        futs = [
            pool.submit(
                upload_one,
                dst,
                bucket,
                f"{args.release}/{rel}",
                endpoint,
                "public, max-age=31536000, immutable",
                "application/zstd",
                aws_env,
                checksums[rel],
                args.force,
            )
            for rel, _, dst in jobs
        ]
        done = 0
        for fut in concurrent.futures.as_completed(futs):
            _, sz, was_skipped = fut.result()
            uploaded_bytes += sz
            if was_skipped:
                skipped += 1
            done += 1
            if done % 20 == 0 or done == len(jobs):
                mbps = (uploaded_bytes * 8 / 1e6) / max(time.perf_counter() - t_up, 0.01)
                print(
                    f"  synced {done}/{len(jobs)} (uploaded {uploaded_bytes/1e9:.2f} GB, skipped {skipped}, {mbps:.0f} Mbps)",
                    flush=True,
                )

    # Upload versioned manifest + top-level latest.json pointer
    upload_one(
        manifest_path,
        bucket,
        f"{args.release}/manifest.json",
        endpoint,
        "public, max-age=300",
        "application/json",
        aws_env,
    )
    upload_one(
        manifest_path,
        bucket,
        "latest.json",
        endpoint,
        "public, max-age=300",
        "application/json",
        aws_env,
    )
    print(
        f"[r2] DONE: uploaded {uploaded_bytes/1e9:.2f} GB in {time.perf_counter()-t_up:.1f}s -> "
        f"{public_url}/{args.release}/manifest.json",
        flush=True,
    )


if __name__ == "__main__":
    main()
