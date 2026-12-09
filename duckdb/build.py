#!/usr/bin/env python3
"""Build a loadable native DuckDB C-API extension (`texspace.duckdb_extension`).

Compiles `texspace-ffi` as a release staticlib, links `duckdb/src/texspace_duckdb.c`
with zero C++ or libduckdb dependency, and stamps the official DuckDB C_STRUCT
extension metadata footer (`v1.2.0` C API -> compatible with DuckDB 1.2 through 1.5+).
"""

from __future__ import annotations

import argparse
import platform
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DUCKDB_DIR = ROOT / "duckdb"
THIRD_PARTY = DUCKDB_DIR / "third_party"


def detect_workspace_version() -> str:
    cargo_toml = ROOT / "Cargo.toml"
    if cargo_toml.exists():
        m = re.search(
            r'\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"',
            cargo_toml.read_text(encoding="utf-8"),
            re.MULTILINE | re.DOTALL,
        )
        if m:
            return f"v{m.group(1)}"
    return "v0.9.1"


def detect_duckdb_platform() -> str:
    sys_name = platform.system().lower()
    mach = platform.machine().lower()
    if sys_name == "darwin":
        return "osx_arm64" if mach in ("arm64", "aarch64") else "osx_amd64"
    if sys_name == "linux":
        return "linux_arm64" if mach in ("arm64", "aarch64") else "linux_amd64"
    if sys_name == "windows":
        return "windows_amd64"
    raise SystemExit(f"Unsupported host platform: {sys_name}/{mach}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Build texspace.duckdb_extension")
    parser.add_argument("--platform", default=detect_duckdb_platform())
    parser.add_argument("--version", default=detect_workspace_version())
    parser.add_argument("--c-api-version", default="v1.2.0")
    parser.add_argument("--skip-cargo", action="store_true")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument(
        "--out",
        type=Path,
        default=ROOT / "target" / "release" / "texspace.duckdb_extension",
    )
    args = parser.parse_args()

    if not args.skip_cargo:
        cmd = ["cargo", "build", "--release", "-p", "texspace-ffi"]
        if args.offline:
            cmd.append("--offline")
        print("[duckdb] building libtexspace_ffi.a ...", flush=True)
        subprocess.run(cmd, cwd=ROOT, check=True)

    staticlib = ROOT / "target" / "release" / "libtexspace_ffi.a"
    if not staticlib.exists():
        raise SystemExit(f"Missing {staticlib}")

    raw_so = args.out.with_suffix(".raw.so")
    raw_so.parent.mkdir(parents=True, exist_ok=True)
    src_c = DUCKDB_DIR / "src" / "texspace_duckdb.c"

    cc_cmd = [
        "cc",
        "-O3",
        "-std=c11",
        "-fPIC",
        "-Wall",
        "-Wextra",
        "-I",
        str(THIRD_PARTY),
        "-shared",
        str(src_c),
        str(staticlib),
        "-o",
        str(raw_so),
    ]
    if platform.system().lower() == "darwin":
        cc_cmd += ["-framework", "Security", "-framework", "CoreFoundation", "-liconv", "-lm"]
    elif platform.system().lower() == "linux":
        cc_cmd += ["-lpthread", "-ldl", "-lm"]

    print(f"[duckdb] linking {raw_so.name} ...", flush=True)
    subprocess.run(cc_cmd, cwd=ROOT, check=True)

    subprocess.run(
        [
            sys.executable,
            str(THIRD_PARTY / "append_extension_metadata.py"),
            "--library-file",
            str(raw_so),
            "--extension-name",
            "texspace",
            "--out-file",
            str(args.out),
            "--duckdb-platform",
            args.platform,
            "--duckdb-version",
            args.c_api_version,
            "--extension-version",
            args.version,
            "--abi-type",
            "C_STRUCT",
        ],
        check=True,
    )
    raw_so.unlink(missing_ok=True)
    print(f"[duckdb] built {args.out} ({args.out.stat().st_size / (1024*1024):.1f} MB)", flush=True)


if __name__ == "__main__":
    main()
