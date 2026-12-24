#!/usr/bin/env python3
"""Build, zstd-compress, SHA-256 hash, and publish texspace mobile offline packs to Cloudflare R2.

Outputs:
  s3://<R2_BUCKET>/mobile/<release>/<pack_id>.db.zst
  s3://<R2_BUCKET>/mobile/<release>/manifest.json
  s3://<R2_BUCKET>/mobile/latest.json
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


def load_dotenv(path: Path) -> None:
    if not path.exists():
        return
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        os.environ.setdefault(k.strip(), v.strip().strip('"').strip("'"))


def compress_zst(src: Path, dst: Path, level: int, force: bool) -> dict:
    dst.parent.mkdir(parents=True, exist_ok=True)
    if force or not dst.exists() or dst.stat().st_mtime < src.stat().st_mtime:
        subprocess.run(
            ["zstd", f"-{level}", "-T0", "--force", str(src), "-o", str(dst)],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    return {
        "raw_bytes": src.stat().st_size,
        "compressed_bytes": dst.stat().st_size,
        "sha256": sha256_file(dst),
    }


def main() -> None:
    ap = argparse.ArgumentParser(description="Build & publish texspace mobile packs to R2")
    ap.add_argument("--config", type=Path, default=ROOT / "config" / "mobile_packs.json")
    ap.add_argument("--db", type=Path, default=ROOT / "data" / "global")
    ap.add_argument("--bin", type=Path, default=ROOT / "target" / "release" / "texspace")
    ap.add_argument("--out-dir", type=Path, default=ROOT / "data" / "mobile_packs")
    ap.add_argument("--zstd-level", type=int, default=12)
    ap.add_argument("--only", type=str, default="", help="Optional comma-separated subset of pack IDs to rebuild & upload (merges into --base-manifest)")
    ap.add_argument("--base-manifest", type=str, default="", help="Existing manifest.json path or URL to preserve untouched packs when --only is set")
    ap.add_argument("--force-build", action="store_true")
    ap.add_argument("--no-upload", action="store_true")
    ap.add_argument("--jobs", type=int, default=4)
    args = ap.parse_args()

    load_dotenv(ROOT / ".env")
    cfg = json.loads(args.config.read_text())
    release = cfg["release"]
    args.out_dir.mkdir(parents=True, exist_ok=True)
    zst_dir = args.out_dir / "zst"
    zst_dir.mkdir(parents=True, exist_ok=True)

    only_set = {x.strip() for x in args.only.split(",") if x.strip()}
    existing_by_id: dict[str, dict] = {}
    if only_set:
        if not args.base_manifest:
            raise SystemExit("--only requires --base-manifest <path-or-url> to preserve untouched packs in manifest.json")
        if args.base_manifest.startswith(("http://", "https://")):
            raw_mf = subprocess.check_output(["curl", "-fsSL", args.base_manifest], text=True)
        else:
            raw_mf = Path(args.base_manifest).read_text()
        for p in json.loads(raw_mf).get("packs", []):
            existing_by_id[p["id"]] = p

    packs_meta: list[dict] = []
    updated_paths: list[str] = []

    # 1. Build world_base
    wb = cfg["world_base"]
    if only_set and "world_base" not in only_set:
        if "world_base" in existing_by_id:
            packs_meta.append(existing_by_id["world_base"])
    else:
        wb_db = args.out_dir / "world_base.db"
        wb_rep_file = args.out_dir / "world_base.report.json"
        if args.force_build or not wb_db.exists() or not wb_rep_file.exists():
            cmd = [
                str(args.bin), "pack-mobile", "world-base",
                "--from", str(args.db),
                "--min-locality-pop", str(wb["min_locality_pop"]),
                "--min-landmark-pop", str(wb["min_landmark_pop"]),
                "--out", str(wb_db),
            ]
            if wb.get("include_postcodes"):
                cmd.append("--include-postcodes")
            print("[mobile] building world_base...", flush=True)
            out = subprocess.check_output(cmd, text=True)
            wb_rep_file.write_text(out)
        wb_rep = json.loads(wb_rep_file.read_text())
        wb_zst = zst_dir / "world_base.db.zst"
        wb_comp = compress_zst(wb_db, wb_zst, args.zstd_level, args.force_build)
        packs_meta.append({
            "id": "world_base",
            "name": wb["name"],
            "kind": "mobile_world_base",
            "path": "world_base.db.zst",
            "entities": wb_rep["entities"],
            "addresses": wb_rep["addresses_kept"],
            "bbox": [round(x, 4) for x in wb_rep["bbox"]],
            **wb_comp,
        })
        updated_paths.append("world_base.db.zst")
        print(
            f"  world_base: {wb_comp['raw_bytes']/1e6:.1f} MB raw -> {wb_comp['compressed_bytes']/1e6:.1f} MB zst "
            f"({wb_rep['entities']:,} entities)",
            flush=True,
        )

    # 2. Build selected (or all) metro packs
    for m in cfg["metros"]:
        pid = m["id"]
        if only_set and pid not in only_set:
            if pid in existing_by_id:
                packs_meta.append(existing_by_id[pid])
            continue
        db_path = args.out_dir / f"{pid}.db"
        rep_path = args.out_dir / f"{pid}.report.json"
        if args.force_build or not db_path.exists() or not rep_path.exists():
            bbox_s = ",".join(str(x) for x in m["bbox"])
            cmd = [
                str(args.bin), "pack-mobile", "metro",
                "--from", str(args.db),
                "--id", pid,
                f"--bbox={bbox_s}",
                "--address-mode", m.get("address_mode", "compact"),
                "--out", str(db_path),
            ]
            out = subprocess.check_output(cmd, text=True)
            rep_path.write_text(out)
        rep = json.loads(rep_path.read_text())
        zst_path = zst_dir / f"{pid}.db.zst"
        comp = compress_zst(db_path, zst_path, args.zstd_level, args.force_build)
        packs_meta.append({
            "id": pid,
            "name": m["name"],
            "kind": "mobile_metro",
            "path": f"{pid}.db.zst",
            "entities": rep["entities"],
            "addresses": rep["addresses_kept"],
            "bbox": m["bbox"],
            **comp,
        })
        updated_paths.append(f"{pid}.db.zst")
        print(
            f"  {pid:12s}: {comp['raw_bytes']/1e6:5.1f} MB raw -> {comp['compressed_bytes']/1e6:4.1f} MB zst "
            f"({rep['addresses_kept']:,}/{rep['addresses_input']:,} rooftops)",
            flush=True,
        )

    public_url = os.environ.get("R2_PUBLIC_URL", "https://shards.texspace.dev").rstrip("/")
    manifest = {
        "schema_version": "1",
        "release": release,
        "benchmark_sha256": sha256_file(ROOT / RECEIPT),
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "base_url": f"{public_url}/mobile/{release}",
        "packs": packs_meta,
    }
    manifest_path = zst_dir / "manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"[mobile] wrote {manifest_path} ({len(packs_meta)} packs)", flush=True)

    if args.no_upload:
        return

    subprocess.run(
        [sys.executable, "scripts/eval_scorecard.py", "--check", "--require-evidence", "--base-ref", "origin/main"],
        cwd=ROOT, check=True,
    )

    check_staged_packs(json.loads(manifest_path.read_text()), release,
                       {rel: zst_dir / rel for rel in updated_paths})
    endpoint = os.environ["R2_ENDPOINT"]
    bucket = os.environ["R2_BUCKET"]
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = os.environ["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = os.environ["R2_SECRET_ACCESS_KEY"]
    env["AWS_DEFAULT_REGION"] = "auto"

    def upload_one(local: Path, key: str, ctype: str, cache: str) -> str:
        subprocess.run(
            [
                "aws", "s3", "cp", str(local), f"s3://{bucket}/{key}",
                "--endpoint-url", endpoint,
                "--content-type", ctype,
                "--cache-control", cache,
            ],
            env=env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        return key

    jobs = [
        (zst_dir / rel, f"mobile/{release}/{rel}", "application/zstd", "public, max-age=31536000, immutable")
        for rel in updated_paths
    ]
    print(f"[mobile] uploading {len(jobs)} compressed packs to s3://{bucket}/mobile/{release}/ ...", flush=True)
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as ex:
        futs = [ex.submit(upload_one, *j) for j in jobs]
        for fut in concurrent.futures.as_completed(futs):
            print("  uploaded:", fut.result(), flush=True)

    for key in (f"mobile/{release}/manifest.json", "mobile/latest.json"):
        upload_one(manifest_path, key, "application/json", "public, max-age=300")
        print("  uploaded:", key, flush=True)

    print(f"\nLIVE MOBILE CATALOG: {public_url}/mobile/latest.json", flush=True)


if __name__ == "__main__":
    main()
