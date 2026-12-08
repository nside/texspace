#!/usr/bin/env python3
"""Upload packed TXG v4 archives (`router.txg` + `shards/*.txg`) to Cloudflare R2 in parallel."""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path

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


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def upload_one(
    local_path: Path,
    bucket: str,
    s3_key: str,
    endpoint: str,
    env: dict[str, str],
    content_type: str,
    cache_control: str,
) -> tuple[str, int, float]:
    t0 = time.monotonic()
    size = local_path.stat().st_size
    cmd = [
        "aws",
        "s3",
        "cp",
        str(local_path),
        f"s3://{bucket}/{s3_key}",
        "--endpoint-url",
        endpoint,
        "--content-type",
        content_type,
        "--cache-control",
        cache_control,
        "--only-show-errors",
    ]
    subprocess.run(cmd, env=env, check=True)
    return s3_key, size, time.monotonic() - t0


def main() -> None:
    ap = argparse.ArgumentParser(description="Upload TXG v4 archives to Cloudflare R2")
    ap.add_argument("--src", type=Path, required=True, help="Directory containing router.txg and shards/*.txg")
    ap.add_argument("--prefix", default="txg/v4", help="R2 key prefix (default: txg/v4)")
    ap.add_argument("--jobs", type=int, default=12, help="Parallel upload workers")
    ap.add_argument("--dry-run", action="store_true")
    args = ap.parse_args()

    # Enforce zero benchmark regressions before publishing shards to Cloudflare R2
    subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "eval_scorecard.py"), "--check"],
        cwd=ROOT,
        check=True,
    )

    load_dotenv(ROOT / ".env")
    bucket = os.environ["R2_BUCKET"]
    endpoint = os.environ["R2_ENDPOINT"]
    public_url = os.environ.get("R2_PUBLIC_URL", "https://shards.texspace.dev").rstrip("/")
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = os.environ["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = os.environ["R2_SECRET_ACCESS_KEY"]
    env.setdefault("AWS_DEFAULT_REGION", "auto")

    router = args.src / "router.txg"
    shards_dir = args.src / "shards"
    if not router.exists():
        raise SystemExit(f"missing {router}")
    shard_files = sorted(shards_dir.glob("*.txg"))
    if not shard_files:
        raise SystemExit(f"no *.txg shards found in {shards_dir}")

    prefix = args.prefix.strip("/")
    files: list[tuple[Path, str]] = [(f, f"{prefix}/shards/{f.name}") for f in shard_files]
    files.append((router, f"{prefix}/router.txg"))
    tz_file = args.src / "tz.txg"
    if tz_file.exists():
        files.append((tz_file, f"{prefix}/tz.txg"))
    layers_dir = args.src / "layers"
    if layers_dir.is_dir():
        for lf in sorted(layers_dir.glob("*.txg")):
            files.append((lf, f"{prefix}/layers/{lf.name}"))

    total_bytes = sum(p.stat().st_size for p, _ in files)
    print(f"Prepared {len(files)} TXG objects ({total_bytes / 1e9:.2f} GB) -> s3://{bucket}/{prefix}/")

    if args.dry_run:
        return

    t0 = time.monotonic()
    done_count = 0
    done_bytes = 0
    with concurrent.futures.ThreadPoolExecutor(max_workers=args.jobs) as ex:
        futs = [
            ex.submit(
                upload_one,
                p,
                bucket,
                key,
                endpoint,
                env,
                "application/octet-stream",
                "public, max-age=31536000, immutable",
            )
            for p, key in files
        ]
        for fut in concurrent.futures.as_completed(futs):
            key, sz, dt = fut.result()
            done_count += 1
            done_bytes += sz
            if done_count % 16 == 0 or done_count == len(files):
                print(
                    f"  [{done_count:3d}/{len(files)}] uploaded {key} "
                    f"({sz / 1e6:.1f} MB in {dt:.1f}s | total {done_bytes / 1e9:.2f}/{total_bytes / 1e9:.2f} GB)",
                    flush=True,
                )

    # Write & upload lightweight manifest.json
    magic = router.read_bytes()[:5]
    fmt = "txg-v4" if magic == b"TXGR\x04" else "txg-v3"
    manifest = {
        "format": fmt,
        "prefix": prefix,
        "base_url": f"{public_url}/{prefix}",
        "router": {
            "path": "router.txg",
            "bytes": router.stat().st_size,
            "sha256": sha256_file(router),
        },
        "shards": [
            {
                "id": f.stem,
                "path": f"shards/{f.name}",
                "bytes": f.stat().st_size,
                "sha256": sha256_file(f),
            }
            for f in shard_files
        ],
        "sidecars": [
            {
                "path": rel,
                "bytes": p.stat().st_size,
                "sha256": sha256_file(p),
            }
            for p, key in files
            if (rel := key[len(prefix) + 1 :]) not in ("router.txg",) and not rel.startswith("shards/")
        ],
        "total_bytes": total_bytes,
    }
    mpath = args.src / "manifest.json"
    mpath.write_text(json.dumps(manifest, indent=2) + "\n")
    upload_one(
        mpath,
        bucket,
        f"{prefix}/manifest.json",
        endpoint,
        env,
        "application/json",
        "public, max-age=300",
    )
    print(f"Done! Uploaded {len(files) + 1} files ({total_bytes / 1e9:.2f} GB) in {time.monotonic() - t0:.1f}s.")


if __name__ == "__main__":
    main()
