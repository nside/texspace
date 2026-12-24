#!/usr/bin/env python3
"""Bind local TXG uploads to completed benchmark runs on the same inputs.

After rebuilding, run `python3 scripts/benchmark_evidence.py prepare` and set
TEXSPACE_BENCH_EVIDENCE=1 for all eight benchmark runs. Use the same --src
and --bin for preparation, verification and publishing if overriding defaults.
The local records in target/ contain no query text. Verification rehashes the
archives. During benchmarks we use file identity and modification times to
avoid hashing the entire planet on every run.
"""
from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import subprocess
import tarfile
import uuid
from pathlib import Path
from typing import Callable

ROOT = Path(__file__).resolve().parents[1]
RECORDS = ROOT / "target" / "benchmark-evidence"
DEFAULT_SRC = ROOT / "data" / "txg_planet_v4"
DEFAULT_BIN = ROOT / "target" / "release" / "texspace"
RECEIPT = "eval/benchmark_evidence.json"


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def digest(value: object) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def check_staged_packs(manifest: dict, release: str, files: dict[str, Path]) -> dict[str, str]:
    """Check only the files being sent, preserving unchanged entries in partial releases."""
    if manifest.get("release") != release or manifest.get("benchmark_sha256") != sha256_file(ROOT / RECEIPT):
        raise ValueError("Staged manifest does not match this release and benchmark record")
    rows = list(manifest.get("packs", []))
    rows.extend(manifest.get(k) for k in ("router", "geoip", "tz"))
    for shard in manifest.get("shards", {}).values():
        rows.extend(shard.get(k) for k in ("core", "buildings", "parcels"))
    by_path = {r["path"]: r for r in rows if r}
    checksums = {}
    for name, path in files.items():
        row = by_path.get(name, {})
        if row.get("compressed_bytes") != path.stat().st_size or row.get("sha256") != sha256_file(path):
            raise ValueError(f"Staged file does not match manifest: {name}")
        checksums[name] = row["sha256"]
    return checksums


def archive_files(src: Path) -> dict[str, Path]:
    router = src / "router.txg"
    shards = sorted((src / "shards").glob("*.txg"))
    layers = sorted((src / "layers").glob("*.txg"))
    files = {router: b"TXGR\x04"}
    files.update(dict.fromkeys(shards, b"TXGS\x04"))
    if (src / "tz.txg").exists():
        files[src / "tz.txg"] = b"TXGZ\x01"
    files.update(dict.fromkeys(layers, b"TXGL\x01"))
    for path, magic in files.items():
        with path.open("rb") as f:
            header = f.read(64)
        if len(header) != 64 or not header.startswith(magic + bytes(3)):
            raise ValueError(f"Invalid TXG archive header in {path}")
        if path == router and (not shards or int.from_bytes(header[10:12], "little") != len(shards)):
            raise ValueError(f"Incomplete or inconsistent shard set in {src}")
    return {p.relative_to(src).as_posix(): p for p in files}


def archive_index(src: Path) -> dict:
    return {key: {"bytes": p.stat().st_size, "sha256": sha256_file(p)}
            for key, p in archive_files(src).items()}


def source_paths() -> list[Path]:
    sources = [ROOT / "Cargo.lock", ROOT / "Cargo.toml"]
    sources.extend(p for p in (ROOT / "crates").rglob("*") if p.suffix in (".rs", ".toml", ".html"))
    return sources


def snapshot(src: Path, binary: Path) -> dict:
    files = {}
    for name, p in archive_files(src).items():
        st = p.stat()
        files[name] = [st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns]
    return {
        "archives": digest(files),
        "binary": sha256_file(binary),
        "source": digest({p.relative_to(ROOT).as_posix(): sha256_file(p) for p in source_paths()}),
    }


def report_names() -> set[str]:
    floors = json.loads((ROOT / "eval" / "benchmark_floors.json").read_text())
    return {spec["report"] for spec in floors["metrics"].values()}


def prepare(src: Path, binary: Path) -> None:
    inputs = snapshot(src, binary)
    release = digest(archive_index(src))
    if inputs != snapshot(src, binary):
        raise ValueError("TXG benchmark inputs changed during preparation")
    RECORDS.mkdir(parents=True, exist_ok=True)
    record = {"inputs": inputs, "release": release, "run": uuid.uuid4().hex}
    (RECORDS / "inputs.json").write_text(json.dumps(record))
    print(f"Prepared TXG release {release}. Set TEXSPACE_BENCH_EVIDENCE=1 on all benchmark runs.")


def checked_record(src: Path, binary: Path) -> dict:
    record = json.loads((RECORDS / "inputs.json").read_text())
    if record["inputs"] != snapshot(src, binary):
        raise ValueError("Source, binary or archives differ from prepared benchmark inputs")
    return record


def start_run(
    report: Path, src: Path, binary: Path, *, full_suite: bool = True
) -> Callable[[], None]:
    if os.environ.get("TEXSPACE_BENCH_EVIDENCE") != "1":
        return lambda: None
    if not full_suite:
        raise ValueError(f"Release evidence requires the complete TXG suite for {report.name}")
    if report.name not in report_names() or report.resolve() != ROOT / "eval" / report.name:
        raise ValueError(f"Expected a tracked benchmark report path, got {report}")
    record = checked_record(src, binary)
    output = RECORDS / f"{report.name}.json"
    output.unlink(missing_ok=True)

    def finish() -> None:
        if record != checked_record(src, binary):
            raise ValueError("Benchmark inputs changed during execution")
        result = {"run": record["run"], "sha256": sha256_file(report)}
        output.write_text(json.dumps(result))

    return finish


def verify(src: Path, binary: Path, index: dict) -> dict:
    record = checked_record(src, binary)
    if record["release"] != digest(index):
        raise ValueError("Archive hashes differ from benchmarked release")
    reports = {}
    for name in sorted(report_names()):
        result = json.loads((RECORDS / f"{name}.json").read_text())
        if result != {"run": record["run"], "sha256": sha256_file(ROOT / "eval" / name)}:
            raise ValueError(f"Missing or stale benchmark run for {name}")
        reports[name] = result["sha256"]
    print(f"Verified local benchmark evidence for TXG release {record['release']}")
    return {
        "source": record["inputs"]["source"],
        "lock": sha256_file(ROOT / "Cargo.lock"),
        "binary": record["inputs"]["binary"],
        "release": record["release"],
        "reports": reports,
    }


def check_receipt(names: set[str], commit: str | None = None) -> None:
    """Check portable evidence without the planet or the original build machine."""
    if commit:
        # Read the exact pushed tree in one Git invocation. Do not extract files
        # into the working tree or trust its current list of source files.
        paths = ["Cargo.toml", "crates", RECEIPT, *(f"eval/{n}" for n in names)]
        data = subprocess.check_output(["git", "archive", "--format=tar", commit, "--", *paths], cwd=ROOT)
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:") as archive:
            files = {m.name: archive.extractfile(m).read() for m in archive if m.isfile()}
        receipt = json.loads(files[RECEIPT])
        sources = {k: hashlib.sha256(v).hexdigest() for k, v in files.items()
                   if k == "Cargo.toml" or
                   (k.startswith("crates/") and k.endswith((".rs", ".toml", ".html")))}
        reports = {n: hashlib.sha256(files[f"eval/{n}"]).hexdigest() for n in names}
    else:
        receipt = json.loads((ROOT / RECEIPT).read_text())
        sources = {p.relative_to(ROOT).as_posix(): sha256_file(p)
                   for p in source_paths() if p != ROOT / "Cargo.lock"}
        reports = {n: sha256_file(ROOT / "eval" / n) for n in names}
    # The repo ignores Cargo.lock. The original file is verified on the build
    # machine and its hash travels with the receipt for clean CI checkouts.
    sources["Cargo.lock"] = receipt.get("lock")
    if receipt.get("source") != digest(sources) or receipt.get("reports") != reports:
        raise ValueError("Sources or reports differ from the verified benchmark run")
    for key in ("binary", "release", "lock"):
        value = receipt.get(key)
        if not isinstance(value, str) or len(value) != 64 or any(c not in "0123456789abcdef" for c in value):
            raise ValueError(f"Invalid benchmark {key} digest")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "verify", "record"))
    parser.add_argument("--src", type=Path, default=DEFAULT_SRC)
    parser.add_argument("--bin", type=Path, default=DEFAULT_BIN)
    args = parser.parse_args()
    try:
        if args.action == "prepare":
            prepare(args.src, args.bin)
        else:
            receipt = verify(args.src, args.bin, archive_index(args.src))
            if args.action == "record":
                (ROOT / RECEIPT).write_text(json.dumps(receipt, indent=2) + "\n")
                print(f"Wrote {RECEIPT}")
    except (OSError, ValueError) as e:
        parser.error(str(e))
