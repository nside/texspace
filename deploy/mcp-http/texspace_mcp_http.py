#!/usr/bin/env python3
"""
Zero-dependency Streamable HTTP MCP (JSON-RPC 2.0) bridge for texspace.

Exposes all 10 read-only texspace geocoding tools at POST /mcp with zero auth,
proxying straight to local `texspace serve` (http://127.0.0.1:4000).
"""

from __future__ import annotations

import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any, Dict, List, Optional

UPSTREAM = os.environ.get("TEXSPACE_UPSTREAM", "http://127.0.0.1:4000").rstrip("/")
HOST = os.environ.get("TEXSPACE_MCP_HOST", "127.0.0.1")
PORT = int(os.environ.get("TEXSPACE_MCP_PORT", "4002"))
MAX_BODY = 1024 * 1024  # 1 MiB
SUPPORTED_PROTOCOLS = ("2025-06-18", "2025-03-26", "2024-11-05")
DEFAULT_PROTOCOL = "2025-03-26"

RO_ANNOTATIONS = {
    "readOnlyHint": True,
    "idempotentHint": True,
    "openWorldHint": False,
}

TOOLS: List[Dict[str, Any]] = [
    {
        "name": "geocode_search",
        "description": "Resolve any freeform address, street intersection, APN/TMK parcel ID, landmark, POI, or typo-ridden location string into precise coordinates with match_level, calibrated confidence, and conflicting_tokens diagnostics.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Freeform location text (e.g. '4865 Mission St, San Francisco, CA 94112', '10 Downing Street, London')."},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 25},
                "profile": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced"},
                "focus_lat": {"type": "number", "description": "Optional soft proximity bias latitude."},
                "focus_lon": {"type": "number", "description": "Optional soft proximity bias longitude."},
                "explain": {"type": "boolean", "default": False},
            },
            "required": ["query"],
        },
    },
    {
        "name": "geocode_verify",
        "description": "Verify and standardize a shipping or civic address: returns deliverable (bool), status, formatted_lines, extracted unit/apt, parcel APN, corrections, and explicit conflicting_tokens (e.g. wrong city vs. postcode).",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Freeform address string to verify (e.g. '4865 Mission St Apt 4B 94112 Oakland')."},
                "housenumber": {"type": "string"},
                "street": {"type": "string"},
                "unit": {"type": "string"},
                "locality": {"type": "string"},
                "region": {"type": "string"},
                "postalcode": {"type": "string"},
                "country": {"type": "string"},
                "focus_lat": {"type": "number"},
                "focus_lon": {"type": "number"},
                "profile": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "delivery"},
            },
        },
    },
    {
        "name": "geocode_structured",
        "description": "Geocode structured address fields (housenumber, street, unit, locality, region, postalcode, apn) with automatic messy-field recovery and explicit field_conflicts reporting.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "address": {"type": "string"},
                "housenumber": {"type": "string"},
                "street": {"type": "string"},
                "unit": {"type": "string"},
                "locality": {"type": "string"},
                "region": {"type": "string"},
                "postalcode": {"type": "string"},
                "country": {"type": "string"},
                "apn": {"type": "string"},
                "profile": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced"},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 25},
            },
        },
    },
    {
        "name": "geocode_reverse",
        "description": "Reverse-geocode a WGS84 (lat, lon) coordinate through 4 tiers: exact Parcel Polygon PIP (APN + situs), nearest rooftop address, nearby POI/street, and enclosing admin hierarchy.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "lat": {"type": "number", "minimum": -90, "maximum": 90},
                "lon": {"type": "number", "minimum": -180, "maximum": 180},
                "radius_m": {"type": "number", "default": 2500},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 25},
            },
            "required": ["lat", "lon"],
        },
    },
    {
        "name": "geocode_autocomplete",
        "description": "Prefix autocomplete for partial addresses, streets, cities, postal codes, and landmarks with optional viewport focus bias.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "prefix": {"type": "string", "description": "Partial user input (e.g. '4865 Miss', 'San Fran')."},
                "focus_lat": {"type": "number"},
                "focus_lon": {"type": "number"},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 25},
            },
            "required": ["prefix"],
        },
    },
    {
        "name": "geocode_nearby",
        "description": "Relational proximity and directional search: pass a natural-language query like 'hospitals within 4km of SFO' or explicit what + anchor/lat+lon + radius_m + direction.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Natural-language spatial query (e.g. 'hospitals within 4km of SFO')."},
                "what": {"type": "string", "description": "Place category or brand filter (e.g. 'hospitals', 'coffee', 'parks')."},
                "anchor": {"type": "string", "description": "Text anchor location to resolve first."},
                "lat": {"type": "number"},
                "lon": {"type": "number"},
                "radius_m": {"type": "number", "default": 2000},
                "direction": {"type": "string", "enum": ["north", "northeast", "east", "southeast", "south", "southwest", "west", "northwest"]},
                "limit": {"type": "integer", "default": 10, "minimum": 1, "maximum": 25},
            },
        },
    },
    {
        "name": "geocode_batch",
        "description": "Geocode up to 500 location strings in parallel in a single tool call.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "queries": {"type": "array", "items": {"type": "string"}, "maxItems": 500},
                "limit": {"type": "integer", "default": 1, "minimum": 1, "maximum": 10},
                "profile": {"type": "string", "enum": ["balanced", "delivery", "real_estate", "consumer", "emergency"], "default": "balanced"},
            },
            "required": ["queries"],
        },
    },
    {
        "name": "geocode_geoip",
        "description": "Offline sub-millisecond IPv4/IPv6 geolocation and ASN lookup (city, region, country, lat/lon, timezone, ASN/org, private/bogon detection).",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "ip": {"type": "string", "description": "Single IPv4 or IPv6 address (e.g. '8.8.8.8')."},
                "ips": {"type": "array", "items": {"type": "string"}, "maxItems": 500},
            },
        },
    },
    {
        "name": "geocode_timezone",
        "description": "Offline sub-millisecond IANA Timezone + DST + RFC 3339 local time lookup for any WGS84 (lat, lon) coordinate and optional Unix timestamp.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {
            "type": "object",
            "properties": {
                "lat": {"type": "number", "minimum": -90, "maximum": 90},
                "lon": {"type": "number", "minimum": -180, "maximum": 180},
                "timestamp": {"type": "integer", "description": "Optional Unix epoch seconds (defaults to current UTC time)."},
                "points": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "lat": {"type": "number"},
                            "lon": {"type": "number"},
                            "timestamp": {"type": "integer"},
                        },
                        "required": ["lat", "lon"],
                    },
                },
            },
        },
    },
    {
        "name": "index_info",
        "description": "Inspect texspace engine health, version, loaded global shard count, timezone/GeoIP status, and OSM minutely sync metadata.",
        "annotations": RO_ANNOTATIONS,
        "inputSchema": {"type": "object", "properties": {}},
    },
]


def upstream_get(path: str, params: Optional[Dict[str, Any]] = None) -> Any:
    qs = ""
    if params:
        clean = {k: str(v) for k, v in params.items() if v is not None and v != ""}
        if clean:
            qs = "?" + urllib.parse.urlencode(clean)
    req = urllib.request.Request(
        f"{UPSTREAM}{path}{qs}",
        headers={"Accept": "application/json", "User-Agent": "texspace-mcp-http/0.9.1"},
    )
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8"))


def upstream_post(path: str, payload: Dict[str, Any]) -> Any:
    body = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        f"{UPSTREAM}{path}",
        data=body,
        method="POST",
        headers={
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": "texspace-mcp-http/0.9.1",
        },
    )
    with urllib.request.urlopen(req, timeout=20) as r:
        return json.loads(r.read().decode("utf-8"))


def execute_tool(name: str, args: Dict[str, Any]) -> Any:
    if name == "geocode_search":
        q = str(args.get("query") or "").strip()
        if not q:
            raise ValueError("Missing required argument: query")
        return upstream_get(
            "/v1/search",
            {
                "text": q,
                "size": int(args.get("limit", 5)),
                "profile": args.get("profile"),
                "focus.point.lat": args.get("focus_lat"),
                "focus.point.lon": args.get("focus_lon"),
                "explain": "true" if args.get("explain") else None,
                "format": "compact",
            },
        )

    if name == "geocode_verify":
        payload: Dict[str, Any] = {}
        if args.get("query"):
            payload["text"] = str(args["query"])
        for k in ("housenumber", "street", "unit", "locality", "region", "postalcode", "country", "profile"):
            if args.get(k) is not None:
                payload[k] = args[k]
        if args.get("focus_lat") is not None:
            payload["focus.point.lat"] = args["focus_lat"]
        if args.get("focus_lon") is not None:
            payload["focus.point.lon"] = args["focus_lon"]
        if not payload:
            raise ValueError("Provide 'query' or structured address fields")
        return upstream_post("/v1/verify", payload)

    if name == "geocode_structured":
        payload = {"format": "compact", "size": int(args.get("limit", 5))}
        for k in ("address", "housenumber", "street", "unit", "locality", "region", "postalcode", "country", "apn", "profile"):
            if args.get(k) is not None:
                payload[k] = args[k]
        return upstream_post("/v1/search/structured", payload)

    if name == "geocode_reverse":
        if args.get("lat") is None or args.get("lon") is None:
            raise ValueError("Missing required arguments: lat, lon")
        radius_km = (float(args["radius_m"]) / 1000.0) if args.get("radius_m") is not None else None
        return upstream_get(
            "/v1/reverse",
            {
                "point.lat": float(args["lat"]),
                "point.lon": float(args["lon"]),
                "size": int(args.get("limit", 5)),
                "boundary.circle.radius": radius_km,
                "format": "compact",
            },
        )

    if name == "geocode_autocomplete":
        prefix = str(args.get("prefix") or "").strip()
        if not prefix:
            raise ValueError("Missing required argument: prefix")
        return upstream_get(
            "/v1/autocomplete",
            {
                "text": prefix,
                "size": int(args.get("limit", 5)),
                "focus.point.lat": args.get("focus_lat"),
                "focus.point.lon": args.get("focus_lon"),
                "format": "compact",
            },
        )

    if name == "geocode_nearby":
        payload = {"format": "compact", "size": int(args.get("limit", 10))}
        if args.get("query"):
            payload["q"] = str(args["query"])
        for k in ("what", "anchor", "radius_m", "direction"):
            if args.get(k) is not None:
                payload[k] = args[k]
        if args.get("lat") is not None:
            payload["point.lat"] = float(args["lat"])
        if args.get("lon") is not None:
            payload["point.lon"] = float(args["lon"])
        return upstream_post("/v1/nearby", payload)

    if name == "geocode_batch":
        queries = args.get("queries")
        if not isinstance(queries, list) or not queries:
            raise ValueError("Missing required non-empty array: queries")
        return upstream_post(
            "/v1/batch",
            {
                "queries": queries[:500],
                "limit": int(args.get("limit", 1)),
                "profile": args.get("profile") or "balanced",
                "format": "compact",
            },
        )

    if name == "geocode_geoip":
        if isinstance(args.get("ips"), list):
            return upstream_post("/v1/geoip/batch", {"ips": args["ips"][:500]})
        if args.get("ip"):
            return upstream_get("/v1/geoip", {"ip": str(args["ip"])})
        raise ValueError("Provide 'ip' or 'ips'")

    if name == "geocode_timezone":
        if isinstance(args.get("points"), list):
            return upstream_post("/v1/timezone/batch", {"points": args["points"][:500]})
        if args.get("lat") is None or args.get("lon") is None:
            raise ValueError("Provide 'lat' and 'lon', or 'points'")
        return upstream_get(
            "/v1/timezone",
            {
                "lat": float(args["lat"]),
                "lon": float(args["lon"]),
                "timestamp": args.get("timestamp"),
            },
        )

    if name == "index_info":
        return upstream_get("/health")

    raise KeyError(f"Unknown tool: {name}")


def handle_rpc(msg: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    if not isinstance(msg, dict):
        return {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}}

    method = msg.get("method", "")
    req_id = msg.get("id")
    if req_id is None or str(method).startswith("notifications/"):
        return None

    if method == "initialize":
        params = msg.get("params") or {}
        client_proto = params.get("protocolVersion")
        proto = client_proto if client_proto in SUPPORTED_PROTOCOLS else DEFAULT_PROTOCOL
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": proto,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {"name": "texspace", "version": "0.9.1"},
                "instructions": (
                    "texspace zero-auth global geocoding MCP server (529.8M rooftops, MIT). "
                    "Use geocode_verify for shipping/checkout validation (check deliverable and conflicting_tokens), "
                    "geocode_search for freeform queries, geocode_reverse for lat/lon, geocode_nearby for proximity, "
                    "and geocode_timezone / geocode_geoip for enrichment."
                ),
            },
        }

    if method == "ping":
        return {"jsonrpc": "2.0", "id": req_id, "result": {}}

    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}}

    if method == "tools/call":
        params = msg.get("params") or {}
        tool_name = params.get("name", "")
        arguments = params.get("arguments") or {}
        if not isinstance(arguments, dict):
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": "arguments must be an object"},
            }
        try:
            data = execute_tool(tool_name, arguments)
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False)}],
                    "structuredContent": data if isinstance(data, dict) else {"data": data},
                    "isError": False,
                },
            }
        except KeyError as exc:
            return {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": str(exc)}}
        except urllib.error.HTTPError as exc:
            detail = exc.read().decode("utf-8", errors="replace")[:400]
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": f"Upstream HTTP {exc.code}: {detail}"}],
                    "isError": True,
                },
            }
        except Exception as exc:
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "content": [{"type": "text", "text": f"Tool error: {exc}"}],
                    "isError": True,
                },
            }

    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": -32601, "message": f"Method not found: {method}"},
    }


class McpHttpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt: str, *args: Any) -> None:
        return  # Keep journal clean under load

    def _cors_headers(self) -> None:
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Access-Control-Allow-Methods", "POST, OPTIONS")
        self.send_header("Access-Control-Allow-Headers", "Content-Type, Accept, Mcp-Session-Id, MCP-Protocol-Version")
        self.send_header("Access-Control-Max-Age", "86400")
        self.send_header("Cache-Control", "no-store")

    def _send_json(self, code: int, obj: Any) -> None:
        raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self._cors_headers()
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_OPTIONS(self) -> None:
        self.send_response(204)
        self._cors_headers()
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self) -> None:
        self._send_json(
            405,
            {
                "error": "Method Not Allowed",
                "message": "This is a Streamable HTTP MCP endpoint. Send JSON-RPC 2.0 POST requests, or see https://texspace.dev/setup to connect your agent.",
            },
        )

    def do_POST(self) -> None:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self._send_json(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Bad Content-Length"}})
            return
        if length <= 0 or length > MAX_BODY:
            self._send_json(413, {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid payload size"}})
            return

        raw_body = self.rfile.read(length)
        try:
            payload = json.loads(raw_body.decode("utf-8"))
        except Exception:
            self._send_json(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}})
            return

        if isinstance(payload, list):
            responses = [r for r in (handle_rpc(item) for item in payload) if r is not None]
            if not responses:
                self.send_response(202)
                self._cors_headers()
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self._send_json(200, responses)
            return

        resp = handle_rpc(payload)
        if resp is None:
            self.send_response(202)
            self._cors_headers()
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self._send_json(200, resp)


def main() -> int:
    srv = ThreadingHTTPServer((HOST, PORT), McpHttpHandler)
    print(f"texspace-mcp-http listening on http://{HOST}:{PORT}/mcp -> {UPSTREAM}", flush=True)
    srv.serve_forever()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
