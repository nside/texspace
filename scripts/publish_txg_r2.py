#!/usr/bin/env python3
"""Upload packed TXG v4 archives (`router.txg` + `shards/*.txg`) to Cloudflare R2 in parallel."""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

if __package__:
    from . import benchmark_evidence as evidence
else:
    import benchmark_evidence as evidence

ROOT = Path(__file__).resolve().parent.parent
IMMUTABLE = "public, max-age=31536000, immutable"


def load_dotenv(path: Path) -> None:
    if not path.exists():
        return
    for line in path.read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        os.environ.setdefault(k.strip(), v.strip().strip('"').strip("'"))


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
    ap.add_argument("--bin", type=Path, default=evidence.DEFAULT_BIN, help="Benchmarked texspace binary")
    ap.add_argument("--prefix", default="txg/v4", help="R2 key prefix (default: txg/v4)")
    ap.add_argument("--jobs", type=int, default=12, help="Parallel upload workers")
    ap.add_argument("--dry-run", action="store_true", help="Preview the release without local run evidence or credentials")
    args = ap.parse_args()

    prefix = args.prefix.strip("/")
    if not prefix or any(part in ("", ".", "..", "releases") for part in prefix.split("/")):
        ap.error("Expected a stable TXG prefix such as txg/v4")
    subprocess.run(
        [sys.executable, "scripts/eval_scorecard.py", "--check", "--require-evidence", "--base-ref", "origin/main"],
        cwd=ROOT,
        check=True,
    )

    try:
        index = evidence.archive_index(args.src)
        if not args.dry_run:
            receipt = evidence.verify(args.src, args.bin, index)
            if receipt != json.loads((ROOT / evidence.RECEIPT).read_text()):
                raise ValueError("Local build differs from the recorded release")
    except (OSError, ValueError) as e:
        ap.error(f"{e}. Check the archives and run scripts/benchmark_evidence.py prepare before benchmarking.")
    release = evidence.digest(index)
    release_prefix = f"{prefix}/releases/{release}"
    files = [(args.src / path, f"{release_prefix}/{path}") for path in index]
    total_bytes = sum(entry["bytes"] for entry in index.values())
    print(f"Prepared {len(files)} TXG objects ({total_bytes / 1e9:.2f} GB) -> {release_prefix}/")
    if args.dry_run:
        return

    load_dotenv(ROOT / ".env")
    bucket = os.environ["R2_BUCKET"]
    endpoint = os.environ["R2_ENDPOINT"]
    public_url = os.environ.get("R2_PUBLIC_URL", "https://shards.texspace.dev").rstrip("/")
    env = os.environ.copy()
    env["AWS_ACCESS_KEY_ID"] = os.environ["R2_ACCESS_KEY_ID"]
    env["AWS_SECRET_ACCESS_KEY"] = os.environ["R2_SECRET_ACCESS_KEY"]
    env.setdefault("AWS_DEFAULT_REGION", "auto")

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
                IMMUTABLE,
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

    # No existing readers use the new prefix until every upload succeeds.
    # Recheck file identities and report hashes before switching the pointer.
    if evidence.verify(args.src, args.bin, index) != receipt:
        raise ValueError("Benchmarked build changed during upload")
    manifest = {
        "format": "txg-v4",
        "release": release,
        "prefix": release_prefix,
        "base_url": f"{public_url}/{release_prefix}",
        "router": {"path": "router.txg", **index["router.txg"]},
        "shards": [
            {"id": Path(path).stem, "path": path, **info}
            for path, info in index.items() if path.startswith("shards/")
        ],
        "sidecars": [
            {"path": path, **info}
            for path, info in index.items() if path != "router.txg" and not path.startswith("shards/")
        ],
        "total_bytes": total_bytes,
    }
    # Each concurrent publisher must switch to its own immutable objects.
    with tempfile.TemporaryDirectory(dir=args.src) as tmp:
        mpath = Path(tmp) / "manifest.json"
        mpath.write_text(json.dumps(manifest, indent=2) + "\n")
        upload_one(mpath, bucket, f"{prefix}/manifest.json", endpoint, env, "application/json", "public, max-age=300")
        mpath.replace(args.src / "manifest.json")
    print(f"Done! Uploaded {len(files) + 1} files ({total_bytes / 1e9:.2f} GB) in {time.monotonic() - t0:.1f}s.")


if __name__ == "__main__":
    main()
