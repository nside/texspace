"""
Zero-dependency Python SDK for texspace backed by the native Rust C FFI (`libtexspace_ffi`).

Usage:
    from texspace import TexspaceEngine

    with TexspaceEngine("data/index") as geo:
        res = geo.search("4865 Mission St, San Francisco, CA 94112", profile="delivery")
        rev = geo.reverse(37.7204, -122.4378)
        ac  = geo.autocomplete("4865 Miss", focus=(37.72, -122.44))
        nb  = geo.nearby(query="hospitals within 2km of SFO")
        st  = geo.structured(housenumber="4865", street="Mission St", locality="San Francisco", postalcode="94112")
        bat = geo.batch(["Pearl Harbor, HI", "Golden Gate Bridge, SF"])
"""

from __future__ import annotations

import ctypes
import json
import os
import sys
from pathlib import Path
from typing import Any, Iterable, Sequence

__all__ = ["TexspaceEngine", "TexspaceError"]


class TexspaceError(RuntimeError):
    """Raised when texspace_ffi fails to load or returns an error envelope."""


def _default_lib_names() -> list[str]:
    if sys.platform == "darwin":
        return ["libtexspace_ffi.dylib"]
    if os.name == "nt":
        return ["texspace_ffi.dll"]
    return ["libtexspace_ffi.so"]


def _locate_library(lib_path: str | Path | None = None) -> Path:
    if lib_path is not None:
        p = Path(lib_path)
        if p.exists():
            return p
        raise TexspaceError(f"libtexspace_ffi not found at {p}")

    env_path = os.environ.get("TEXSPACE_LIB")
    if env_path and Path(env_path).exists():
        return Path(env_path)

    pkg_dir = Path(__file__).resolve().parent
    pkg_root = Path(__file__).resolve().parents[2]
    search_dirs = [
        pkg_dir / "_libs",
        pkg_dir,
        pkg_root / "target" / "release",
        pkg_root / "target" / "debug",
        Path.cwd() / "target" / "release",
        Path.cwd() / "target" / "debug",
    ]
    names = _default_lib_names()
    for d in search_dirs:
        for name in names:
            cand = d / name
            if cand.exists():
                return cand
    raise TexspaceError(
        "Could not locate libtexspace_ffi shared library. "
        "Run `cargo build --release -p texspace-ffi` or set TEXSPACE_LIB=/path/to/libtexspace_ffi.dylib."
    )


def _bind_lib(path: Path) -> ctypes.CDLL:
    lib = ctypes.CDLL(str(path))
    c_void_p = ctypes.c_void_p
    c_char_p = ctypes.c_char_p
    c_double = ctypes.c_double
    c_size_t = ctypes.c_size_t

    lib.texspace_open.argtypes = [c_char_p]
    lib.texspace_open.restype = c_void_p

    lib.texspace_open_with_overlays.argtypes = [c_char_p, c_char_p]
    lib.texspace_open_with_overlays.restype = c_void_p

    lib.texspace_close.argtypes = [c_void_p]
    lib.texspace_close.restype = None

    lib.texspace_free_string.argtypes = [c_void_p]
    lib.texspace_free_string.restype = None

    lib.texspace_meta_json.argtypes = [c_void_p]
    lib.texspace_meta_json.restype = c_void_p

    lib.texspace_search_json.argtypes = [c_void_p, c_char_p, c_char_p]
    lib.texspace_search_json.restype = c_void_p

    lib.texspace_structured_json.argtypes = [c_void_p, c_char_p]
    lib.texspace_structured_json.restype = c_void_p

    lib.texspace_reverse_json.argtypes = [c_void_p, c_double, c_double, c_double, c_size_t, c_char_p]
    lib.texspace_reverse_json.restype = c_void_p

    lib.texspace_autocomplete_json.argtypes = [c_void_p, c_char_p, c_char_p]
    lib.texspace_autocomplete_json.restype = c_void_p

    lib.texspace_nearby_json.argtypes = [c_void_p, c_char_p]
    lib.texspace_nearby_json.restype = c_void_p

    lib.texspace_batch_json.argtypes = [c_void_p, c_char_p, c_size_t, c_char_p]
    lib.texspace_batch_json.restype = c_void_p

    if hasattr(lib, "texspace_geoip_json"):
        lib.texspace_geoip_json.argtypes = [c_void_p, c_char_p]
        lib.texspace_geoip_json.restype = c_void_p
    if hasattr(lib, "texspace_geoip_batch_json"):
        lib.texspace_geoip_batch_json.argtypes = [c_void_p, c_char_p]
        lib.texspace_geoip_batch_json.restype = c_void_p
    if hasattr(lib, "texspace_timezone_json"):
        lib.texspace_timezone_json.argtypes = [c_void_p, c_double, c_double, ctypes.c_int64]
        lib.texspace_timezone_json.restype = c_void_p
    if hasattr(lib, "texspace_timezone_batch_json"):
        lib.texspace_timezone_batch_json.argtypes = [c_void_p, c_char_p]
        lib.texspace_timezone_batch_json.restype = c_void_p

    return lib


class TexspaceEngine:
    """In-process sub-2ms TEXSPACE geocoding engine backed by native Rust `libtexspace_ffi`."""

    def __init__(
        self,
        db_path: str | Path,
        overlays: Sequence[str | Path] | None = None,
        lib_path: str | Path | None = None,
    ) -> None:
        self._lib = _bind_lib(_locate_library(lib_path))
        db_bytes = str(db_path).encode("utf-8")
        if overlays:
            ov_json = json.dumps([str(p) for p in overlays]).encode("utf-8")
            handle = self._lib.texspace_open_with_overlays(db_bytes, ov_json)
        else:
            handle = self._lib.texspace_open(db_bytes)
        if not handle:
            raise TexspaceError(f"Failed to open TEXSPACE index at {db_path}")
        self._handle: int | None = int(handle)

    def close(self) -> None:
        if self._handle:
            self._lib.texspace_close(ctypes.c_void_p(self._handle))
            self._handle = None

    def __enter__(self) -> "TexspaceEngine":
        return self

    def __exit__(self, *_exc: Any) -> None:
        self.close()

    def __del__(self) -> None:
        try:
            self.close()
        except Exception:
            pass

    def _require_handle(self) -> ctypes.c_void_p:
        if not self._handle:
            raise TexspaceError("TexspaceEngine handle is closed")
        return ctypes.c_void_p(self._handle)

    def _consume_json(self, ptr: int | None) -> dict[str, Any]:
        if not ptr:
            raise TexspaceError("FFI returned NULL pointer")
        try:
            raw = ctypes.cast(ptr, ctypes.c_char_p).value
            data = json.loads(raw.decode("utf-8")) if raw else {}
        finally:
            self._lib.texspace_free_string(ctypes.c_void_p(ptr))
        if isinstance(data, dict) and "error" in data and isinstance(data["error"], dict):
            raise TexspaceError(f"{data['error'].get('code')}: {data['error'].get('message')}")
        return data

    def meta(self) -> dict[str, Any]:
        ptr = self._lib.texspace_meta_json(self._require_handle())
        return self._consume_json(ptr)

    def search(
        self,
        query: str,
        *,
        limit: int = 5,
        focus: tuple[float, float] | None = None,
        boundary_rect: tuple[float, float, float, float] | None = None,
        profile: str = "balanced",
        fmt: str = "compact",
        explain: bool = False,
    ) -> dict[str, Any]:
        opts: dict[str, Any] = {
            "limit": limit,
            "profile": profile,
            "format": fmt,
            "explain": explain,
        }
        if focus is not None:
            opts["focus_lat"], opts["focus_lon"] = focus
        if boundary_rect is not None:
            opts["boundary_rect"] = list(boundary_rect)
        ptr = self._lib.texspace_search_json(
            self._require_handle(),
            query.encode("utf-8"),
            json.dumps(opts).encode("utf-8"),
        )
        return self._consume_json(ptr)

    def structured(
        self,
        *,
        address: str | None = None,
        housenumber: str | None = None,
        street: str | None = None,
        unit: str | None = None,
        neighbourhood: str | None = None,
        locality: str | None = None,
        county: str | None = None,
        region: str | None = None,
        postalcode: str | None = None,
        country: str | None = None,
        apn: str | None = None,
        profile: str = "balanced",
        limit: int = 5,
        fmt: str = "compact",
        explain: bool = False,
    ) -> dict[str, Any]:
        payload = {
            k: v
            for k, v in {
                "address": address,
                "housenumber": housenumber,
                "street": street,
                "unit": unit,
                "neighbourhood": neighbourhood,
                "locality": locality,
                "county": county,
                "region": region,
                "postalcode": postalcode,
                "country": country,
                "apn": apn,
                "profile": profile,
                "limit": limit,
                "format": fmt,
                "explain": explain,
            }.items()
            if v is not None
        }
        ptr = self._lib.texspace_structured_json(
            self._require_handle(),
            json.dumps(payload).encode("utf-8"),
        )
        return self._consume_json(ptr)

    def reverse(
        self,
        lat: float,
        lon: float,
        *,
        radius_m: float = 2500.0,
        limit: int = 5,
        fmt: str = "compact",
    ) -> dict[str, Any]:
        ptr = self._lib.texspace_reverse_json(
            self._require_handle(),
            float(lat),
            float(lon),
            float(radius_m),
            int(limit),
            fmt.encode("utf-8"),
        )
        return self._consume_json(ptr)

    def autocomplete(
        self,
        prefix: str,
        *,
        limit: int = 5,
        focus: tuple[float, float] | None = None,
        boundary_rect: tuple[float, float, float, float] | None = None,
        fmt: str = "compact",
    ) -> dict[str, Any]:
        opts: dict[str, Any] = {"limit": limit, "format": fmt}
        if focus is not None:
            opts["focus_lat"], opts["focus_lon"] = focus
        if boundary_rect is not None:
            opts["boundary_rect"] = list(boundary_rect)
        ptr = self._lib.texspace_autocomplete_json(
            self._require_handle(),
            prefix.encode("utf-8"),
            json.dumps(opts).encode("utf-8"),
        )
        return self._consume_json(ptr)

    def nearby(
        self,
        *,
        query: str | None = None,
        what: str | None = None,
        anchor: str | None = None,
        point: tuple[float, float] | None = None,
        radius_m: float | None = None,
        direction: str | None = None,
        limit: int = 10,
        fmt: str = "compact",
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"limit": limit, "format": fmt}
        if query:
            payload["query"] = query
        if what:
            payload["what"] = what
        if anchor:
            payload["anchor"] = anchor
        if point is not None:
            payload["lat"], payload["lon"] = point
        if radius_m is not None:
            payload["radius_m"] = float(radius_m)
        if direction:
            payload["direction"] = direction
        ptr = self._lib.texspace_nearby_json(
            self._require_handle(),
            json.dumps(payload).encode("utf-8"),
        )
        return self._consume_json(ptr)

    def batch(
        self,
        queries: Iterable[str],
        *,
        limit: int = 1,
        profile: str = "balanced",
    ) -> dict[str, Any]:
        q_list = list(queries)
        ptr = self._lib.texspace_batch_json(
            self._require_handle(),
            json.dumps(q_list).encode("utf-8"),
            int(limit),
            profile.encode("utf-8"),
        )
        return self._consume_json(ptr)

    def geoip(self, ip: str) -> dict[str, Any]:
        """Offline sub-millisecond GeoIP lookup (IPv4/IPv6 + ASN/org)."""
        ptr = self._lib.texspace_geoip_json(
            self._require_handle(),
            ip.encode("utf-8"),
        )
        return self._consume_json(ptr)

    def geoip_batch(self, ips: Iterable[str]) -> dict[str, Any]:
        """Batch offline GeoIP lookup for an iterable of IPv4/IPv6 strings."""
        ip_list = list(ips)
        ptr = self._lib.texspace_geoip_batch_json(
            self._require_handle(),
            json.dumps(ip_list).encode("utf-8"),
        )
        return self._consume_json(ptr)

    def timezone(
        self,
        lat: float,
        lon: float,
        *,
        timestamp: int | None = None,
    ) -> dict[str, Any]:
        """Offline sub-millisecond IANA Timezone + DST + RFC 3339 local time lookup."""
        ts = -(1 << 63) if timestamp is None else int(timestamp)
        ptr = self._lib.texspace_timezone_json(
            self._require_handle(),
            float(lat),
            float(lon),
            ctypes.c_int64(ts),
        )
        return self._consume_json(ptr)

    def timezone_batch(
        self,
        points: Iterable[dict[str, Any] | tuple[float, float] | tuple[float, float, int | None]],
    ) -> dict[str, Any]:
        """Batch offline IANA Timezone lookup for an iterable of `(lat, lon[, ts])` or dicts."""
        payload: list[dict[str, Any]] = []
        for p in points:
            if isinstance(p, dict):
                payload.append(p)
            elif len(p) == 3:
                payload.append({"lat": float(p[0]), "lon": float(p[1]), "timestamp": p[2]})
            else:
                payload.append({"lat": float(p[0]), "lon": float(p[1])})
        ptr = self._lib.texspace_timezone_batch_json(
            self._require_handle(),
            json.dumps(payload).encode("utf-8"),
        )
        return self._consume_json(ptr)
