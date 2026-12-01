"""Build script for platform-specific `texspace` wheels bundling `libtexspace_ffi`."""

from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path
from setuptools import setup

try:
    from setuptools.command.bdist_wheel import bdist_wheel as _bdist_wheel
except ImportError:
    try:
        from wheel.bdist_wheel import bdist_wheel as _bdist_wheel
    except ImportError:
        _bdist_wheel = None

ROOT = Path(__file__).resolve().parent
REPO_ROOT = ROOT.parent
LIBS_DIR = ROOT / "texspace" / "_libs"


def _copy_native_lib() -> bool:
    """Copy a prebuilt `libtexspace_ffi` into `texspace/_libs/` if available."""
    env_lib = os.environ.get("TEXSPACE_BUNDLE_LIB")
    candidates: list[Path] = []
    if env_lib:
        candidates.append(Path(env_lib))
    for name in ("libtexspace_ffi.dylib", "libtexspace_ffi.so", "texspace_ffi.dll"):
        candidates.append(REPO_ROOT / "target" / "release" / name)
        candidates.append(LIBS_DIR / name)
    for src in candidates:
        if src.exists():
            LIBS_DIR.mkdir(parents=True, exist_ok=True)
            dst = LIBS_DIR / src.name
            if src.resolve() != dst.resolve():
                shutil.copy2(src, dst)
            return True
    return False


HAS_NATIVE = _copy_native_lib()

cmdclass = {}
if _bdist_wheel is not None and HAS_NATIVE:
    class PlatformWheel(_bdist_wheel):
        def finalize_options(self) -> None:
            super().finalize_options()
            self.root_is_pure = False

        def get_tag(self) -> tuple[str, str, str]:
            _, _, plat = super().get_tag()
            return ("py3", "none", plat)

    cmdclass["bdist_wheel"] = PlatformWheel

setup(cmdclass=cmdclass)
