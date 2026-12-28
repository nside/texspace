#!/usr/bin/env python3
"""
Single-source-of-truth multi-page documentation generator for texspace.

Compiles docs/**/*.md and TXG_SPEC.md into clean static HTML pages under
site/docs.html and site/docs/**/*.html, emits the cross-page search index
(site/assets/docs-search-index.json), updates site/sitemap.xml, and validates
all links, GFM anchors, theme tokens, privacy constraints, and jargon rules.

Zero third-party dependencies — Python 3 standard library only.
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime
import html
import json
import os
import re
import sys
import unicodedata
from html.parser import HTMLParser
from pathlib import Path
from typing import Dict, List, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parent.parent
SITE_DIR = REPO_ROOT / "site"
DOCS_DIR = REPO_ROOT / "docs"
GITHUB_BLOB_BASE = "https://github.com/nside/texspace/blob/main"
GITHUB_TREE_BASE = "https://github.com/nside/texspace/tree/main"
SITE_ORIGIN = "https://texspace.dev"

CSS_STYLES_VER = "16"
CSS_DOCS_VER = "4"
JS_THEME_VER = "1"
WASM_SDK_VER = "45"
JS_DOCS_VER = WASM_SDK_VER
SEARCH_INDEX_VER = "8"

BANNED_PREAMBLE_JARGON = [
    "TXGL",
    "TXGO",
    "TXGR",
    "TXGS",
    "TXGZ",
    "PMTiles",
    "HTTP 206",
    "Damerau-Levenshtein",
    "CellUnion",
    "S2 Hilbert",
]


@dataclasses.dataclass
class PageSpec:
    source: str          # repo-relative markdown path
    url: str             # clean URL path, e.g. "/docs" or "/docs/territory-enrichment"
    out_file: str        # repo-relative HTML path, e.g. "site/docs.html"
    nav_group: str       # sidebar group title
    nav_label: str       # sidebar display label
    title_override: Optional[str] = None
    description_override: Optional[str] = None
    eyebrow_override: Optional[str] = None


MANIFEST: List[PageSpec] = [
    # Overview
    PageSpec("docs/README.md", "/docs", "site/docs.html", "Overview", "Documentation Home"),
    PageSpec("docs/quickstart.md", "/docs/quickstart", "site/docs/quickstart.html", "Overview", "5-Minute Quickstart"),

    # Use Cases (product-led)
    PageSpec("docs/use-cases/checkout-autocomplete.md", "/docs/checkout-autocomplete", "site/docs/checkout-autocomplete.html", "Use Cases", "Checkout & Verification"),
    PageSpec("docs/use-cases/store-locators.md", "/docs/store-locators", "site/docs/store-locators.html", "Use Cases", "Store Locators & Nearby"),
    PageSpec("docs/use-cases/interactive-maps.md", "/docs/interactive-maps", "site/docs/interactive-maps.html", "Use Cases", "Interactive Maps"),
    PageSpec("docs/use-cases/territory-enrichment.md", "/docs/territory-enrichment", "site/docs/territory-enrichment.html", "Use Cases", "Territory & Data Enrichment"),
    PageSpec("docs/use-cases/batch-and-analytics.md", "/docs/batch-and-analytics", "site/docs/batch-and-analytics.html", "Use Cases", "Private Batch CSV & SQL"),
    PageSpec("docs/use-cases/ai-agents-mcp.md", "/docs/ai-agents-mcp", "site/docs/ai-agents-mcp.html", "Use Cases", "AI Agents & MCP Tools"),
    PageSpec("docs/use-cases/offline-mobile.md", "/docs/offline-mobile", "site/docs/offline-mobile.html", "Use Cases", "Offline Mobile Apps"),

    # Guides
    PageSpec("docs/guides/migrating-and-trust.md", "/docs/migrating-and-trust", "site/docs/migrating-and-trust.html", "Guides", "Migrating, Comparisons & Trust"),
    PageSpec("docs/guides/address-search-and-typos.md", "/docs/address-search-and-typos", "site/docs/address-search-and-typos.html", "Guides", "Address Search & Typos"),
    PageSpec("docs/guides/coordinates-and-grids.md", "/docs/coordinates-and-grids", "site/docs/coordinates-and-grids.html", "Guides", "Coordinates & Spatial Grids"),
    PageSpec("docs/guides/deployment-and-self-hosting.md", "/docs/hosting-and-deployment", "site/docs/hosting-and-deployment.html", "Guides", "Hosting & Self-Hosting"),

    # Technical Reference
    PageSpec("docs/reference/js-sdk.md", "/docs/reference/js-sdk", "site/docs/reference/js-sdk.html", "Reference", "JavaScript / TypeScript SDK"),
    PageSpec("docs/reference/cli.md", "/docs/reference/cli", "site/docs/reference/cli.html", "Reference", "CLI Reference"),
    PageSpec("docs/reference/http-api.md", "/docs/reference/http-api", "site/docs/reference/http-api.html", "Reference", "HTTP REST API"),
    PageSpec("docs/reference/embedded-sdks.md", "/docs/reference/embedded", "site/docs/reference/embedded.html", "Reference", "Embedded SDKs (Rust/Py/DuckDB)"),

    # Internals
    PageSpec("docs/architecture.md", "/docs/architecture", "site/docs/architecture.html", "Internals", "Architecture"),
    PageSpec(
        "TXG_SPEC.md",
        "/docs/txg-format",
        "site/docs/txg-format.html",
        "Internals",
        "TXG Binary Specification",
        title_override="TXG Binary Format Specification",
        description_override="Byte-level wire specification for immutable Hilbert-clustered TXG v4 archives (TXGR, TXGS, TXGZ, TXGL, TXGO) queried over HTTP 206 Range.",
        eyebrow_override="Internals · Binary Specification",
    ),
]

SOURCE_TO_URL: Dict[str, str] = {p.source: p.url for p in MANIFEST}
NAV_GROUPS_ORDER = ["Overview", "Use Cases", "Guides", "Reference", "Internals"]

USE_CASE_CARDS = [
    {
        "url": "/docs/checkout-autocomplete",
        "demo_url": "/checkout",
        "demo_label": "Prototype: /checkout",
        "tag": "E-Commerce & Forms",
        "title": "Checkout & Address Verification",
        "desc": "Drop-in address autocomplete, sibling form autofill, unit extraction, and rooftop deliverability checks.",
        "replaces": "Google Places, Smarty, Loqate",
        "wide": False,
    },
    {
        "url": "/docs/store-locators",
        "demo_url": "/locator",
        "demo_label": "Prototype: /locator",
        "tag": "Retail & Logistics",
        "title": "Store Locators & Nearby Search",
        "desc": "Load your own private stores, warehouses, or EV chargers and answer \"within 5km of\" queries.",
        "replaces": "Algolia GeoSearch, Mapbox, PostGIS",
        "wide": False,
    },
    {
        "url": "/docs/interactive-maps",
        "demo_url": "https://nside.github.io/texspace/",
        "demo_label": "Prototype: MapLibre",
        "tag": "Maps & Visualization",
        "title": "Interactive Maps & Search",
        "desc": "Add a viewport-biased search bar and click-to-reverse geocoding to MapLibre GL JS in 3 lines.",
        "replaces": "Mapbox Search JS, Google Maps",
        "wide": False,
    },
    {
        "url": "/docs/territory-enrichment",
        "demo_url": "/enrich",
        "demo_label": "Prototype: /enrich",
        "tag": "Territories & Risk",
        "title": "Territory & Data Enrichment",
        "desc": "Check delivery zones, sales territories, flood maps, states, and local timezones without PostGIS.",
        "replaces": "Managed PostGIS PIP APIs, Carto",
        "wide": False,
    },
    {
        "url": "/docs/batch-and-analytics",
        "demo_url": "/batch",
        "demo_label": "Prototype: /batch",
        "tag": "Data Engineering",
        "title": "Private Batch CSV & Warehouse SQL",
        "desc": "Geocode sensitive CSVs in-browser with zero rows uploaded, or run vectorized DuckDB SQL offline.",
        "replaces": "Paid bulk CSV & batch APIs",
        "wide": False,
    },
    {
        "url": "/docs/ai-agents-mcp",
        "demo_url": "/agents",
        "demo_label": "Prototype: /agents",
        "tag": "AI & Tool Use",
        "title": "AI Agents & MCP Tools",
        "desc": "Ground Claude, Cursor, or custom LLM workflows with 9 local tools and ~70% smaller compact JSON.",
        "replaces": "External geocoding tools",
        "wide": False,
    },
    {
        "url": "/docs/offline-mobile",
        "demo_url": "/offline",
        "demo_label": "Prototype: /offline",
        "tag": "Mobile & Field Operations",
        "title": "Offline Mobile & Air-Gapped Apps",
        "desc": "Ship 4.2–54.9 MB downloadable metro packs inside iOS Swift, Android Kotlin, or 100% air-gapped web apps with zero internet required.",
        "replaces": "Online-only mobile location SDKs",
        "wide": True,
    },
]


# ---------------------------------------------------------------------------
# GFM Slugging & Frontmatter
# ---------------------------------------------------------------------------

def strip_md_inline(text: str) -> str:
    """Strip inline Markdown markup to plain text for slugs and search indexing."""
    # Replace links [label](url) with label
    s = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)
    # Protect inline code contents so literal `<form>` / `<texspace-address-input>` stay intact
    code_stash: List[str] = []

    def _stash_code(m: re.Match) -> str:
        idx = len(code_stash)
        code_stash.append(m.group(2))
        return f"\x00C{idx}\x00"

    s = re.sub(r"(`+)(.+?)\1", _stash_code, s)
    # Remove bold/italic markers
    s = re.sub(r"\*\*([^*]+)\*\*", r"\1", s)
    s = re.sub(r"__([^_]+)__", r"\1", s)
    s = re.sub(r"\*([^*]+)\*", r"\1", s)
    # Strip raw HTML tags outside code spans
    s = re.sub(r"<[^>]+>", "", s)
    # Restore code span text
    s = re.sub(r"\x00C(\d+)\x00", lambda m: code_stash[int(m.group(1))], s)
    return s.strip()


def gfm_slug(heading_text: str, seen: Dict[str, int]) -> str:
    """Match github-slugger rules: lowercase, keep word chars/spaces/hyphens/underscores, space -> hyphen."""
    plain = strip_md_inline(heading_text).lower()
    out_chars: List[str] = []
    for ch in plain:
        if ch in (" ", "-", "_"):
            out_chars.append(ch)
        else:
            cat = unicodedata.category(ch)
            # Keep letters and decimal/number characters
            if cat.startswith("L") or cat.startswith("N"):
                out_chars.append(ch)
    base = "".join(out_chars).strip().replace(" ", "-")
    if not base:
        base = "section"
    count = seen.get(base, 0)
    seen[base] = count + 1
    return base if count == 0 else f"{base}-{count}"


def parse_frontmatter(raw: str) -> Tuple[Dict[str, str], str]:
    """Parse simple key: value YAML frontmatter at top of Markdown file."""
    if not raw.startswith("---\n"):
        return {}, raw
    end = raw.find("\n---\n", 4)
    if end == -1:
        return {}, raw
    fm_block = raw[4:end]
    body = raw[end + 5:]
    meta: Dict[str, str] = {}
    for line in fm_block.splitlines():
        line = line.strip()
        if not line or line.startswith("#") or ":" not in line:
            continue
        k, v = line.split(":", 1)
        v = v.strip()
        if len(v) >= 2 and ((v[0] == '"' and v[-1] == '"') or (v[0] == "'" and v[-1] == "'")):
            v = v[1:-1]
        meta[k.strip()] = v
    return meta, body


# ---------------------------------------------------------------------------
# Interactive Sandbox & Use-Case Grid Templates
# ---------------------------------------------------------------------------

def render_use_case_grid() -> str:
    cards: List[str] = []
    for c in USE_CASE_CARDS:
        wide_cls = " uc-card-wide" if c["wide"] else ""
        ext_attrs = ' target="_blank" rel="noopener"' if c["demo_url"].startswith("http") else ""
        cards.append(
            f'<div class="uc-card{wide_cls}">'
            f'<a class="uc-card-main" href="{c["url"]}">'
            f'<div class="uc-card-top">'
            f'<span class="uc-tag">{html.escape(c["tag"])}</span>'
            f'<span class="uc-arrow" aria-hidden="true">Guide &rarr;</span>'
            f'</div>'
            f'<div class="uc-title">{html.escape(c["title"])}</div>'
            f'<div class="uc-desc">{html.escape(c["desc"])}</div>'
            f'</a>'
            f'<div class="uc-card-foot">'
            f'<span class="uc-replaces">Replaces: {html.escape(c["replaces"])}</span>'
            f'<a class="uc-proto-pill" href="{html.escape(c["demo_url"], quote=True)}"{ext_attrs}>{html.escape(c["demo_label"])} &nearr;</a>'
            f'</div>'
            f'</div>'
        )
    return '<div class="uc-grid">\n' + "\n".join(cards) + "\n</div>"


def render_sandbox(kind: str) -> str:
    if kind == "checkout":
        return """<div class="docs-sandbox" id="sb-checkout">
  <div class="sb-head">
    <div class="sb-title">Try It Live: Drop-In Checkout Form &amp; Verification</div>
    <span class="sb-badge">LIVE IN BROWSER &middot; 0 SERVERS</span>
  </div>
  <p class="sb-desc">Type an address (or click a sample) to test real autocomplete, automatic sibling form autofill, unit extraction, and deliverability verification running locally in WebAssembly.</p>
  <div class="sb-chips">
    <button type="button" class="sb-chip" data-sb-checkout="2750 Middlefield Rd, Palo Alto, CA">2750 Middlefield Rd, Palo Alto</button>
    <button type="button" class="sb-chip" data-sb-checkout="4865 Mission St Apt 4B 94112 Sacramento">Wrong city test (Sacramento vs 94112)</button>
    <button type="button" class="sb-chip" data-sb-checkout="10 Downing Street, London">10 Downing Street, London</button>
  </div>
  <div class="sb-checkout-grid">
    <form class="sb-checkout-form" id="sb-checkout-form" onsubmit="return false;">
      <div class="sb-field">
        <label for="sb-checkout-input">Street address</label>
        <texspace-address-input id="sb-checkout-input" name="address1" verify geoip="auto" placeholder="Start typing any address..."></texspace-address-input>
      </div>
      <div class="sb-field-row">
        <div class="sb-field">
          <label for="sb-ck-apt">Apt / Suite</label>
          <input id="sb-ck-apt" name="address2" autocomplete="shipping address-line2" placeholder="Unit" />
        </div>
        <div class="sb-field">
          <label for="sb-ck-city">City</label>
          <input id="sb-ck-city" name="city" autocomplete="shipping address-level2" placeholder="City" />
        </div>
      </div>
      <div class="sb-field-row">
        <div class="sb-field">
          <label for="sb-ck-state">State / Region</label>
          <input id="sb-ck-state" name="state" autocomplete="shipping address-level1" placeholder="State" />
        </div>
        <div class="sb-field">
          <label for="sb-ck-zip">Postal code</label>
          <input id="sb-ck-zip" name="zip" autocomplete="shipping postal-code" placeholder="Postal code" />
        </div>
      </div>
      <div class="sb-field">
        <label for="sb-ck-country">Country</label>
        <input id="sb-ck-country" name="country" autocomplete="shipping country-name" placeholder="Country" />
      </div>
    </form>
    <div>
      <div id="sb-checkout-meta" class="sb-meta">Select a suggestion or click a sample above to inspect texspace:select detail.</div>
      <pre id="sb-checkout-out" class="sb-out">{
  "tip": "Start typing a global address on the left — sibling inputs autofill automatically."
}</pre>
    </div>
  </div>
</div>"""

    if kind == "nearby":
        return """<div class="docs-sandbox" id="sb-nearby">
  <div class="sb-head">
    <div class="sb-title">Try It Live: Private Locations + Natural-Language Nearby Search</div>
    <span class="sb-badge">LIVE IN BROWSER &middot; 0 SERVERS</span>
  </div>
  <p class="sb-desc">Three demo Acme locations (a San Francisco warehouse, a Palo Alto EV superhub, and a London flagship store) are mounted in browser memory alongside 529.8M global public rooftops and places.</p>
  <div class="sb-chips">
    <button type="button" class="sb-chip" data-sb-nb="warehouses within 2km of 4865 Mission St, San Francisco, CA 94112">Warehouses near 4865 Mission St</button>
    <button type="button" class="sb-chip" data-sb-nb="chargers within 3km of 2750 Middlefield Rd, Palo Alto, CA">EV chargers near Palo Alto</button>
    <button type="button" class="sb-chip" data-sb-nb="stations within 2km of 10 Downing Street, London">Stations near 10 Downing St</button>
  </div>
  <div class="sb-row">
    <input id="sb-nb-input" class="sb-input" type="text" value="warehouses within 2km of 4865 Mission St, San Francisco, CA 94112" aria-label="Nearby search query" />
    <button type="button" id="sb-nb-run" class="btn btn-primary btn-sm">Run Nearby</button>
  </div>
  <div id="sb-nb-meta" class="sb-meta">Ready &mdash; click Run Nearby or choose a sample.</div>
  <pre id="sb-nb-out" class="sb-out">// Output appears here (includes exact distance_m, bearing_deg, and custom properties)</pre>
</div>"""

    if kind == "enrich":
        return """<div class="docs-sandbox" id="sb-enrich">
  <div class="sb-head">
    <div class="sb-title">Try It Live: Coordinate Enrichment (Address + Timezone + Territories)</div>
    <span class="sb-badge">LIVE IN BROWSER &middot; 0 SERVERS</span>
  </div>
  <p class="sb-desc">Enriches any coordinate with reverse address, IANA timezone, and live point-in-polygon territory matches (US States + World Countries) in a single parallel call.</p>
  <div class="sb-chips">
    <button type="button" class="sb-chip" data-sb-enr="37.72047,-122.43765">San Francisco, CA</button>
    <button type="button" class="sb-chip" data-sb-enr="37.4342,-122.1325">Palo Alto, CA</button>
    <button type="button" class="sb-chip" data-sb-enr="51.50334,-0.12740">London, UK</button>
    <button type="button" class="sb-chip" data-sb-enr="35.6762,139.6503">Tokyo, JP</button>
  </div>
  <div class="sb-row">
    <input id="sb-enr-lat" class="sb-input" type="text" value="37.72047" aria-label="Latitude" placeholder="Latitude" />
    <input id="sb-enr-lon" class="sb-input" type="text" value="-122.43765" aria-label="Longitude" placeholder="Longitude" />
    <button type="button" id="sb-enr-run" class="btn btn-primary btn-sm">Run Enrich</button>
  </div>
  <div id="sb-enr-meta" class="sb-meta">Ready &mdash; click Run Enrich or choose a city.</div>
  <pre id="sb-enr-out" class="sb-out">// Output appears here (reverse address, timezone, state/country matches)</pre>
</div>"""

    if kind == "search":
        return """<div class="docs-sandbox" id="sb-search">
  <div class="sb-head">
    <div class="sb-title">Try It Live: Typo-Tolerant Search &amp; Address Verification</div>
    <span class="sb-badge">LIVE IN BROWSER &middot; 0 SERVERS</span>
  </div>
  <p class="sb-desc">Test spelling mistakes, swapped letters, wrong-city mismatches, and unit extraction directly against the global index.</p>
  <div class="sb-chips">
    <button type="button" class="sb-chip" data-sb-search="4865 Mision St, San Francisco, CA 94112" data-sb-mode="search">Typo: 4865 Mision St</button>
    <button type="button" class="sb-chip" data-sb-search="10 Dwoning Street, London" data-sb-mode="search">Transposition: 10 Dwoning St</button>
    <button type="button" class="sb-chip" data-sb-search="4865 Mission St Apt 4B 94112 Sacramento" data-sb-mode="verify">Verify wrong city (Sacramento)</button>
    <button type="button" class="sb-chip" data-sb-search="2750 Mid" data-sb-mode="autocomplete" data-sb-focus="37.4419,-122.1430">Autocomplete: 2750 Mid</button>
  </div>
  <div class="sb-row">
    <select id="sb-search-mode" class="sb-select" aria-label="Query mode">
      <option value="search">search()</option>
      <option value="verify">verify()</option>
      <option value="autocomplete">autocomplete()</option>
    </select>
    <input id="sb-search-input" class="sb-input" type="text" value="4865 Mision St, San Francisco, CA 94112" aria-label="Address query" />
    <button type="button" id="sb-search-run" class="btn btn-primary btn-sm">Run</button>
  </div>
  <div id="sb-search-meta" class="sb-meta">Ready &mdash; click Run or pick a typo sample.</div>
  <pre id="sb-search-out" class="sb-out">// Output appears here</pre>
</div>"""

    if kind == "spatial":
        return """<div class="docs-sandbox" id="sb-spatial">
  <div class="sb-head">
    <div class="sb-title">Try It Live: Zero-Network Coordinate &amp; Spatial Grid Converter</div>
    <span class="sb-badge">0 NETWORK REQUESTS &middot; PURE WASM</span>
  </div>
  <p class="sb-desc">Paste decimal coordinates, DMS, Plus Codes, H3, S2, Geohash, slippy map tiles, WKT, or a map URL to decode and convert across every format in sub-millisecond local time.</p>
  <div class="sb-chips">
    <button type="button" class="sb-chip" data-sb-sp="849VQHFQ+5W">Plus Code: 849VQHFQ+5W</button>
    <button type="button" class="sb-chip" data-sb-sp="h3:8928308280fffff">H3: 8928308280fffff</button>
    <button type="button" class="sb-chip" data-sb-sp="s2:8085808c">S2: 8085808c</button>
    <button type="button" class="sb-chip" data-sb-sp="37°46'29.6&quot;N 122°25'09.8&quot;W">DMS: 37°46'29.6"N ...</button>
    <button type="button" class="sb-chip" data-sb-sp="14/2621/6331">Tile: 14/2621/6331</button>
  </div>
  <div class="sb-row">
    <input id="sb-sp-input" class="sb-input" type="text" value="849VQHFQ+5W" aria-label="Coordinate or spatial code" />
    <button type="button" id="sb-sp-run" class="btn btn-primary btn-sm">Convert</button>
  </div>
  <div id="sb-sp-meta" class="sb-meta">Ready &mdash; runs completely offline in your browser.</div>
  <pre id="sb-sp-out" class="sb-out">// Decoded coordinates + S2 / H3 / Geohash / Plus Code / Tile / WKT output</pre>
</div>"""

    raise ValueError(f"Unknown sandbox directive: {kind}")


# ---------------------------------------------------------------------------
# Markdown Compiler
# ---------------------------------------------------------------------------

def rewrite_link_href(raw_href: str, source_rel: str) -> Tuple[str, bool]:
    """Rewrite relative .md links to clean /docs/... URLs or GitHub blob links.
    Returns (rewritten_href, open_in_new_tab).
    """
    href = raw_href.strip()
    if not href or href.startswith("#") or href.startswith("mailto:"):
        return href, False
    if href.startswith("http://") or href.startswith("https://"):
        is_external = not href.startswith(SITE_ORIGIN)
        return href, is_external
    if href.startswith("/"):
        return href, False

    # Split fragment
    if "#" in href:
        path_part, frag = href.split("#", 1)
        frag_suffix = "#" + frag
    else:
        path_part, frag_suffix = href, ""

    src_dir = (REPO_ROOT / source_rel).parent
    resolved = (src_dir / path_part).resolve()
    try:
        rel_to_repo = resolved.relative_to(REPO_ROOT).as_posix()
    except ValueError:
        return href, False

    if rel_to_repo in SOURCE_TO_URL:
        return SOURCE_TO_URL[rel_to_repo] + frag_suffix, False

    if resolved.is_dir():
        return f"{GITHUB_TREE_BASE}/{rel_to_repo}{frag_suffix}", True
    return f"{GITHUB_BLOB_BASE}/{rel_to_repo}{frag_suffix}", True


def render_inline(text: str, source_rel: str) -> str:
    """Render inline Markdown (code, links, bold, italic) safely."""
    placeholders: List[str] = []

    def stash(html_fragment: str) -> str:
        idx = len(placeholders)
        placeholders.append(html_fragment)
        return f"\x00P{idx}\x00"

    # 1. Inline code spans (handle ``code`` and `code`)
    def repl_code(m: re.Match) -> str:
        inner = m.group(2)
        return stash(f"<code>{html.escape(inner)}</code>")

    s = re.sub(r"(`+)(.+?)\1", repl_code, text)

    # 2. Markdown links [label](url) — process label recursively for nested inline code/bold
    def repl_link(m: re.Match) -> str:
        label_raw = m.group(1)
        href_raw = m.group(2)
        href, external = rewrite_link_href(href_raw, source_rel)
        label_html = render_inline_no_links(label_raw, placeholders)
        attrs = f'href="{html.escape(href, quote=True)}"'
        if external:
            attrs += ' target="_blank" rel="noopener"'
        return stash(f"<a {attrs}>{label_html}</a>")

    s = re.sub(r"\[([^\]]+)\]\(([^)\s]+)\)", repl_link, s)

    # 3. Escape remaining raw HTML entities
    s = html.escape(s)

    # 4. Bold (**text** or __text__)
    s = re.sub(r"\*\*([^*]+?)\*\*", r"<strong>\1</strong>", s)
    s = re.sub(r"__([^_]+?)__", r"<strong>\1</strong>", s)

    # 5. Italic (*text*) — careful not to eat math/glob asterisks
    s = re.sub(r"(?<!\*)\*([^*\n]+?)\*(?!\*)", r"<em>\1</em>", s)

    # 6. Restore stashed placeholders
    for _ in range(3):
        if "\x00P" not in s:
            break
        s = re.sub(r"\x00P(\d+)\x00", lambda m: placeholders[int(m.group(1))], s)
    return s


def render_inline_no_links(text: str, shared_placeholders: List[str]) -> str:
    """Render bold/italic inside link labels where inline code may already be stashed."""
    s = html.escape(text)
    s = re.sub(r"\*\*([^*]+?)\*\*", r"<strong>\1</strong>", s)
    s = re.sub(r"(?<!\*)\*([^*\n]+?)\*(?!\*)", r"<em>\1</em>", s)
    s = re.sub(r"\x00P(\d+)\x00", lambda m: shared_placeholders[int(m.group(1))], s)
    return s


def split_table_row(line: str) -> List[str]:
    """Split a GFM table row respecting escaped pipes \\|."""
    s = line.strip()
    if s.startswith("|"):
        s = s[1:]
    if s.endswith("|"):
        s = s[:-1]
    cells: List[str] = []
    buf: List[str] = []
    i = 0
    while i < len(s):
        if s[i] == "\\" and i + 1 < len(s) and s[i + 1] == "|":
            buf.append("|")
            i += 2
        elif s[i] == "|":
            cells.append("".join(buf).strip())
            buf = []
            i += 1
        else:
            buf.append(s[i])
            i += 1
    cells.append("".join(buf).strip())
    return cells


def is_table_separator(line: str) -> bool:
    s = line.strip()
    if "|" not in s:
        return False
    cells = split_table_row(s)
    if not cells:
        return False
    return all(bool(re.match(r"^:?-{2,}:?$", c.strip())) for c in cells if c.strip() != "")


def parse_table_alignments(line: str) -> List[str]:
    aligns: List[str] = []
    for c in split_table_row(line):
        c = c.strip()
        if c.startswith(":") and c.endswith(":"):
            aligns.append("center")
        elif c.endswith(":"):
            aligns.append("right")
        else:
            aligns.append("left")
    return aligns


def render_code_block(code: str, lang: str) -> str:
    label = lang.strip() or "text"
    return (
        f'<div class="docs-code-block">'
        f'<div class="docs-code-bar">'
        f'<span class="docs-code-lang">{html.escape(label)}</span>'
        f'<button type="button" class="docs-copy-btn">Copy</button>'
        f'</div>'
        f'<pre><code>{html.escape(code)}</code></pre>'
        f'</div>'
    )


@dataclasses.dataclass
class CompiledMarkdown:
    h1_text: str
    body_html: str
    toc: List[Tuple[int, str, str]]          # (level, id, plain_text)
    sections_text: List[Tuple[str, str, str]]  # (anchor_id, title, plain_body)


def compile_markdown(
    body: str,
    source_rel: str,
    replaces_banner: Optional[str] = None,
    demo_url: Optional[str] = None,
    demo_label: Optional[str] = None,
    inside_tab: bool = False,
) -> CompiledMarkdown:
    lines = body.splitlines()
    n = len(lines)
    i = 0

    slug_counts: Dict[str, int] = {}
    toc: List[Tuple[int, str, str]] = []
    sections_text: List[Tuple[str, str, str]] = []
    current_sec_id = ""
    current_sec_title = ""
    current_sec_buf: List[str] = []
    h1_text = ""
    h1_emitted = False
    out: List[str] = []

    def flush_section() -> None:
        nonlocal current_sec_buf
        if current_sec_title or current_sec_buf:
            snippet = " ".join(current_sec_buf)
            snippet = re.sub(r"\s+", " ", snippet).strip()
            sections_text.append((current_sec_id, current_sec_title, snippet))
        current_sec_buf = []

    def skip_following_table(idx: int) -> int:
        """After <!-- use-case-grid -->, skip the GitHub fallback markdown table if immediately present."""
        j = idx
        while j < n and lines[j].strip() == "":
            j += 1
        if j + 1 < n and "|" in lines[j] and is_table_separator(lines[j + 1]):
            j += 2
            while j < n and "|" in lines[j] and lines[j].strip() != "":
                j += 1
            return j
        return idx

    while i < n:
        line = lines[i]
        stripped = line.strip()

        # Blank line
        if not stripped:
            i += 1
            continue

        # HTML comment directives
        if stripped == "<!-- use-case-grid -->":
            out.append(render_use_case_grid())
            i = skip_following_table(i + 1)
            continue

        m_sb = re.match(r"^<!--\s*sandbox:([a-z0-9_-]+)\s*-->$", stripped)
        if m_sb:
            out.append(render_sandbox(m_sb.group(1)))
            i += 1
            continue

        if stripped == "<!-- tabs -->":
            i += 1
            tab_lines: List[str] = []
            while i < n and lines[i].strip() != "<!-- /tabs -->":
                tab_lines.append(lines[i])
                i += 1
            if i < n and lines[i].strip() == "<!-- /tabs -->":
                i += 1
            # Split tab_lines on "### Tab Label"
            tabs: List[Tuple[str, List[str]]] = []
            cur_label: Optional[str] = None
            cur_buf: List[str] = []
            for tl in tab_lines:
                m_th = re.match(r"^###\s+(.+)$", tl.strip())
                if m_th:
                    if cur_label is not None:
                        tabs.append((cur_label, cur_buf))
                    cur_label = m_th.group(1).strip()
                    cur_buf = []
                else:
                    cur_buf.append(tl)
            if cur_label is not None:
                tabs.append((cur_label, cur_buf))

            if tabs:
                btns: List[str] = []
                panels: List[str] = []
                for idx_t, (label, t_body) in enumerate(tabs):
                    active_cls = " active" if idx_t == 0 else ""
                    aria_sel = "true" if idx_t == 0 else "false"
                    hidden_attr = "" if idx_t == 0 else " hidden"
                    btns.append(
                        f'<button type="button" class="docs-tab-btn{active_cls}" role="tab" aria-selected="{aria_sel}">'
                        f'{html.escape(label)}</button>'
                    )
                    sub = compile_markdown("\n".join(t_body), source_rel, inside_tab=True)
                    panels.append(f'<div class="docs-tab-panel" role="tabpanel"{hidden_attr}>{sub.body_html}</div>')
                out.append(
                    '<div class="docs-tabs">'
                    '<div class="docs-tab-bar" role="tablist">' + "".join(btns) + "</div>"
                    + "".join(panels)
                    + "</div>"
                )
            continue

        # Fenced code block (``` or ````)
        m_fence = re.match(r"^(`{3,})([a-zA-Z0-9_+-]*)\s*$", stripped)
        if m_fence:
            fence_str = m_fence.group(1)
            lang = m_fence.group(2)
            i += 1
            code_lines: List[str] = []
            while i < n and not lines[i].strip().startswith(fence_str):
                code_lines.append(lines[i])
                i += 1
            if i < n:
                i += 1
            out.append(render_code_block("\n".join(code_lines), lang))
            continue

        # Horizontal rule
        if re.match(r"^(\*{3,}|-{3,}|_{3,})$", stripped):
            out.append("<hr />")
            i += 1
            continue

        # Headings (# .. ####)
        m_h = re.match(r"^(#{1,4})\s+(.+?)\s*#*\s*$", stripped)
        if m_h:
            level = len(m_h.group(1))
            raw_text = m_h.group(2)
            plain = strip_md_inline(raw_text)
            slug = gfm_slug(raw_text, slug_counts)

            if level == 1 and not h1_emitted and not inside_tab:
                h1_text = plain
                h1_emitted = True
                current_sec_id = ""
                current_sec_title = plain
                out.append(f"<h1>{render_inline(raw_text, source_rel)}</h1>")
                if replaces_banner or demo_url:
                    bar_parts = []
                    if demo_url:
                        ext_attrs = ' target="_blank" rel="noopener"' if demo_url.startswith("http") else ""
                        lbl = demo_label or "Open Working Prototype"
                        bar_parts.append(
                            f'<a class="docs-proto-btn" href="{html.escape(demo_url, quote=True)}"{ext_attrs}>'
                            f'<span class="docs-proto-dot" aria-hidden="true"></span>'
                            f'<span>{html.escape(lbl)}</span>'
                            f'<span aria-hidden="true">&nearr;</span>'
                            f'</a>'
                        )
                    if replaces_banner:
                        bar_parts.append(
                            f'<div class="docs-replaces"><strong>Replaces</strong> '
                            f'<span>{html.escape(replaces_banner)}</span></div>'
                        )
                    out.append(f'<div class="docs-hero-bar">{"".join(bar_parts)}</div>')
            else:
                if not inside_tab and level in (2, 3):
                    flush_section()
                    current_sec_id = slug
                    current_sec_title = plain
                    toc.append((level, slug, plain))
                out.append(
                    f'<h{level} id="{html.escape(slug, quote=True)}">'
                    f'{render_inline(raw_text, source_rel)}'
                    f'<a class="heading-anchor" href="#{html.escape(slug, quote=True)}" aria-label="Link to {html.escape(plain, quote=True)}">#</a>'
                    f'</h{level}>'
                )
            i += 1
            continue

        # Blockquote / GitHub Alert (> [!TIP])
        if stripped.startswith(">"):
            bq_lines: List[str] = []
            while i < n and lines[i].strip().startswith(">"):
                content = re.sub(r"^>\s?", "", lines[i].strip())
                bq_lines.append(content)
                i += 1
            m_alert = re.match(r"^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\]$", bq_lines[0].strip()) if bq_lines else None
            if m_alert:
                kind = m_alert.group(1).lower()
                inner = "\n".join(bq_lines[1:]).strip()
                # When demo_url is already rendered in the hero CTA bar, skip the GitHub-only leading Working Prototype TIP
                if demo_url and kind == "tip" and inner.startswith("**Working Prototype:**"):
                    continue
                inner_html = render_inline(inner, source_rel)
                current_sec_buf.append(strip_md_inline(inner))
                out.append(
                    f'<div class="docs-callout docs-callout-{kind}">'
                    f'<div class="docs-callout-title">{html.escape(m_alert.group(1))}</div>'
                    f'<p>{inner_html}</p>'
                    f'</div>'
                )
            else:
                inner = " ".join(x for x in bq_lines if x).strip()
                current_sec_buf.append(strip_md_inline(inner))
                out.append(f"<blockquote><p>{render_inline(inner, source_rel)}</p></blockquote>")
            continue

        # GFM Table
        if "|" in line and i + 1 < n and is_table_separator(lines[i + 1]):
            headers = split_table_row(line)
            aligns = parse_table_alignments(lines[i + 1])
            i += 2
            rows: List[List[str]] = []
            while i < n and "|" in lines[i] and lines[i].strip() != "":
                rows.append(split_table_row(lines[i]))
                i += 1
            th_html = []
            for idx_c, h_cell in enumerate(headers):
                al = aligns[idx_c] if idx_c < len(aligns) else "left"
                style = f' style="text-align:{al}"' if al != "left" else ""
                th_html.append(f"<th{style}>{render_inline(h_cell, source_rel)}</th>")
            tr_html = []
            for r in rows:
                tds = []
                for idx_c in range(len(headers)):
                    val = r[idx_c] if idx_c < len(r) else ""
                    al = aligns[idx_c] if idx_c < len(aligns) else "left"
                    style = f' style="text-align:{al}"' if al != "left" else ""
                    tds.append(f"<td{style}>{render_inline(val, source_rel)}</td>")
                    current_sec_buf.append(strip_md_inline(val))
                tr_html.append("<tr>" + "".join(tds) + "</tr>")
            out.append(
                '<div class="docs-table-wrap"><table class="docs-table">'
                f'<thead><tr>{"".join(th_html)}</tr></thead>'
                f'<tbody>{"".join(tr_html)}</tbody>'
                '</table></div>'
            )
            continue

        # Unordered list (- or *)
        if re.match(r"^[-*]\s+", stripped):
            items: List[str] = []
            while i < n:
                cur = lines[i]
                cur_s = cur.strip()
                if re.match(r"^[-*]\s+", cur_s) and not cur.startswith("  "):
                    item_text = re.sub(r"^[-*]\s+", "", cur_s)
                    i += 1
                    # Gather indented continuation or nested bullets
                    sub_lines: List[str] = []
                    while i < n and (lines[i].startswith("  ") or lines[i].startswith("\t")):
                        sub_lines.append(lines[i].strip())
                        i += 1
                    if sub_lines and any(re.match(r"^[-*]\s+", sl) for sl in sub_lines):
                        sub_items = []
                        for sl in sub_lines:
                            if not sl:
                                continue
                            clean_sl = re.sub(r"^[-*]\s+", "", sl)
                            current_sec_buf.append(strip_md_inline(clean_sl))
                            sub_items.append(f"<li>{render_inline(clean_sl, source_rel)}</li>")
                        current_sec_buf.append(strip_md_inline(item_text))
                        items.append(
                            f"<li>{render_inline(item_text, source_rel)}<ul>{''.join(sub_items)}</ul></li>"
                        )
                    else:
                        full = " ".join([item_text] + sub_lines).strip()
                        current_sec_buf.append(strip_md_inline(full))
                        items.append(f"<li>{render_inline(full, source_rel)}</li>")
                else:
                    break
            out.append("<ul>\n" + "\n".join(items) + "\n</ul>")
            continue

        # Ordered list (1. 2. ...)
        if re.match(r"^\d+\.\s+", stripped):
            items = []
            while i < n and re.match(r"^\d+\.\s+", lines[i].strip()):
                item_text = re.sub(r"^\d+\.\s+", "", lines[i].strip())
                i += 1
                sub_lines = []
                while i < n and (lines[i].startswith("  ") or lines[i].startswith("\t")) and not re.match(r"^\d+\.\s+", lines[i].strip()):
                    sub_lines.append(lines[i].strip())
                    i += 1
                if sub_lines and any(re.match(r"^[-*]\s+", sl) for sl in sub_lines):
                    sub_items = []
                    for sl in sub_lines:
                        if not sl:
                            continue
                        clean_sl = re.sub(r"^[-*]\s+", "", sl)
                        current_sec_buf.append(strip_md_inline(clean_sl))
                        sub_items.append(f"<li>{render_inline(clean_sl, source_rel)}</li>")
                    current_sec_buf.append(strip_md_inline(item_text))
                    items.append(
                        f"<li>{render_inline(item_text, source_rel)}<ul>{''.join(sub_items)}</ul></li>"
                    )
                else:
                    full = " ".join([item_text] + sub_lines).strip()
                    current_sec_buf.append(strip_md_inline(full))
                    items.append(f"<li>{render_inline(full, source_rel)}</li>")
            out.append("<ol>\n" + "\n".join(items) + "\n</ol>")
            continue

        # Paragraph
        para_lines: List[str] = []
        while i < n:
            cur = lines[i]
            cur_s = cur.strip()
            if not cur_s:
                break
            if (
                cur_s.startswith("#")
                or cur_s.startswith("```")
                or cur_s.startswith(">")
                or cur_s.startswith("<!--")
                or re.match(r"^[-*]\s+", cur_s)
                or re.match(r"^\d+\.\s+", cur_s)
                or re.match(r"^(\*{3,}|-{3,}|_{3,})$", cur_s)
                or ("|" in cur and i + 1 < n and is_table_separator(lines[i + 1]))
            ):
                break
            para_lines.append(cur_s)
            i += 1
        para = " ".join(para_lines).strip()
        if para:
            current_sec_buf.append(strip_md_inline(para))
            out.append(f"<p>{render_inline(para, source_rel)}</p>")

    flush_section()
    return CompiledMarkdown(
        h1_text=h1_text,
        body_html="\n".join(out),
        toc=toc,
        sections_text=sections_text,
    )


# ---------------------------------------------------------------------------
# Full HTML Page Shell
# ---------------------------------------------------------------------------

def render_sidebar_nav(active_url: str) -> str:
    groups_html: List[str] = []
    for grp in NAV_GROUPS_ORDER:
        pages = [p for p in MANIFEST if p.nav_group == grp]
        links: List[str] = []
        for p in pages:
            cls = "docs-nav-link active" if p.url == active_url else "docs-nav-link"
            aria = ' aria-current="page"' if p.url == active_url else ""
            links.append(
                f'<li><a class="{cls}" href="{p.url}"{aria}>{html.escape(p.nav_label)}</a></li>'
            )
        groups_html.append(
            f'<div class="docs-nav-group">'
            f'<div class="docs-nav-title">{html.escape(grp)}</div>'
            f'<ul class="docs-nav-list">{"".join(links)}</ul>'
            f'</div>'
        )
    return "\n".join(groups_html)


def render_toc_column(toc: List[Tuple[int, str, str]], source_rel: str) -> str:
    items = []
    for level, slug, label in toc:
        depth_cls = " depth-3" if level == 3 else ""
        items.append(
            f'<li><a class="docs-toc-link{depth_cls}" href="#{html.escape(slug, quote=True)}">'
            f'{html.escape(label)}</a></li>'
        )
    toc_block = (
        f'<div class="docs-toc-title">On this page</div>'
        f'<ul class="docs-toc-list" id="docs-toc">{"".join(items)}</ul>'
        if items
        else ""
    )
    edit_url = f"{GITHUB_BLOB_BASE}/{source_rel}"
    return (
        f'<aside class="docs-toc-col" aria-label="On this page">'
        f'{toc_block}'
        f'<div class="docs-toc-meta">'
        f'<a href="{html.escape(edit_url, quote=True)}" target="_blank" rel="noopener">View source on GitHub &nearr;</a>'
        f'<a href="/checkout">Checkout Prototype &nearr;</a>'
        f'<a href="/locator">Store Locator Prototype &nearr;</a>'
        f'<a href="/enrich">Territory Enrich Prototype &nearr;</a>'
        f'<a href="/batch">Private Batch CSV &nearr;</a>'
        f'<a href="/agents">AI Agents / MCP Prototype &nearr;</a>'
        f'<a href="/offline">100% Offline Prototype &nearr;</a>'
        f'<a href="/demo">Interactive Map Demo &nearr;</a>'
        f'</div>'
        f'</aside>'
    )


def render_pager(idx: int) -> str:
    prev_p = MANIFEST[idx - 1] if idx > 0 else None
    next_p = MANIFEST[idx + 1] if idx + 1 < len(MANIFEST) else None
    parts = []
    if prev_p:
        parts.append(
            f'<a class="docs-pager-card" href="{prev_p.url}">'
            f'<span class="docs-pager-label">&larr; Previous</span>'
            f'<span class="docs-pager-title">{html.escape(prev_p.nav_label)}</span>'
            f'</a>'
        )
    if next_p:
        parts.append(
            f'<a class="docs-pager-card docs-pager-next" href="{next_p.url}">'
            f'<span class="docs-pager-label">Next &rarr;</span>'
            f'<span class="docs-pager-title">{html.escape(next_p.nav_label)}</span>'
            f'</a>'
        )
    return '<nav class="docs-pager" aria-label="Page navigation">' + "".join(parts) + "</nav>"


def render_page_html(
    spec: PageSpec,
    idx: int,
    meta: Dict[str, str],
    compiled: CompiledMarkdown,
) -> str:
    title = spec.title_override or meta.get("title") or compiled.h1_text or spec.nav_label
    full_title = f"{title} — texspace Docs" if spec.url != "/docs" else "texspace Developer Documentation"
    desc = (
        spec.description_override
        or meta.get("description")
        or "Developer documentation for texspace — open-source global geocoding, address verification, territory enrichment, and offline mobile search."
    )
    eyebrow = spec.eyebrow_override or meta.get("eyebrow") or spec.nav_group
    canonical = f"{SITE_ORIGIN}{spec.url}"

    breadcrumbs = ""
    if spec.url != "/docs":
        breadcrumbs = (
            f'<nav class="docs-breadcrumbs" aria-label="Breadcrumb">'
            f'<a href="/docs">Docs</a>'
            f'<span aria-hidden="true">/</span>'
            f'<span>{html.escape(spec.nav_group)}</span>'
            f'</nav>'
        )

    sidebar_nav = render_sidebar_nav(spec.url)
    toc_col = render_toc_column(compiled.toc, spec.source)
    pager = render_pager(idx)

    return f"""<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>{html.escape(full_title)}</title>
  <meta name="description" content="{html.escape(desc, quote=True)}" />
  <meta name="robots" content="index, follow" />
  <meta name="theme-color" content="#0a0c0f" />
  <link rel="canonical" href="{html.escape(canonical, quote=True)}" />

  <meta property="og:type" content="article" />
  <meta property="og:site_name" content="texspace" />
  <meta property="og:url" content="{html.escape(canonical, quote=True)}" />
  <meta property="og:title" content="{html.escape(full_title, quote=True)}" />
  <meta property="og:description" content="{html.escape(desc, quote=True)}" />
  <meta property="og:image" content="{SITE_ORIGIN}/assets/og.png" />
  <meta name="twitter:card" content="summary_large_image" />

  <link rel="icon" type="image/svg+xml" href="/assets/favicon.svg" />
  <link rel="preconnect" href="https://shards.texspace.dev" crossorigin />
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link href="https://fonts.googleapis.com/css2?family=IBM+Plex+Mono:wght@400;500;600&family=IBM+Plex+Sans:wght@400;500;600;700&display=swap" rel="stylesheet" />
  <link rel="stylesheet" href="/assets/styles.css?v={CSS_STYLES_VER}" />
  <link rel="stylesheet" href="/assets/docs.css?v={CSS_DOCS_VER}" />
  <script>(function(){{try{{var s=localStorage.getItem('texspace-theme');var t=(s==='light'||s==='dark')?s:(window.matchMedia&&window.matchMedia('(prefers-color-scheme: light)').matches?'light':'dark');document.documentElement.setAttribute('data-theme',t);}}catch(_){{}}}})();</script>
</head>
<body data-docs-url="{html.escape(spec.url, quote=True)}" data-search-index="/assets/docs-search-index.json?v={SEARCH_INDEX_VER}">

  <header class="site-header docs-header">
    <div class="wrap header-inner docs-header-inner">
      <div style="display:inline-flex;align-items:center;gap:10px;">
        <button type="button" id="docs-mobile-toggle" class="docs-mobile-menu-btn" aria-label="Open documentation menu" aria-expanded="false">Menu</button>
        <a href="/" class="brand">
          <span class="brand-mark" aria-hidden="true"></span>
          <span class="brand-name">texspace</span>
          <span class="brand-ver mono">v1.0.0</span>
        </a>
      </div>

      <nav class="nav" aria-label="Primary">
        <a href="/benchmarks">Benchmarks</a>
        <a href="/how-it-works">How It Works</a>
        <a href="/pricing">Pricing</a>
        <a href="/checkout">Prototypes</a>
        <a href="/docs" class="nav-active">Docs</a>
        <a href="https://github.com/nside/texspace" target="_blank" rel="noopener">GitHub</a>
      </nav>

      <div class="header-actions">
        <button type="button" class="theme-toggle" data-theme-toggle aria-label="Toggle light or dark mode">Light</button>
        <a href="/demo" class="btn btn-primary btn-sm">Map Demo &rarr;</a>
      </div>
    </div>
  </header>

  <div id="docs-drawer-backdrop" class="docs-drawer-backdrop" hidden></div>

  <div class="docs-shell">
    <aside id="docs-sidebar" class="docs-sidebar" aria-label="Documentation navigation">
      <button type="button" class="docs-search-btn docs-sidebar-search" data-open-docs-search>
        <span class="docs-search-btn-label">Search all docs...</span>
        <kbd class="docs-kbd">&#8984;K</kbd>
      </button>
      <nav id="docs-nav">
        {sidebar_nav}
      </nav>
    </aside>

    <main class="docs-main">
      <article class="docs-article">
        {breadcrumbs}
        <div class="docs-eyebrow">{html.escape(eyebrow)}</div>
        {compiled.body_html}
        {pager}
      </article>
    </main>

    {toc_col}
  </div>

  <footer class="site-footer">
    <div class="wrap footer-inner">
      <div class="footer-meta">
        <strong>texspace</strong> &middot; MIT License. Open-source global geocoding, address verification, territory enrichment, and offline mobile search.
      </div>
      <div class="footer-links mono">
        <a href="/">home</a>
        <a href="/benchmarks">/benchmarks</a>
        <a href="/how-it-works">/how-it-works</a>
        <a href="/pricing">/pricing</a>
        <a href="/checkout">/checkout</a>
        <a href="/locator">/locator</a>
        <a href="/enrich">/enrich</a>
        <a href="/batch">/batch</a>
        <a href="/agents">/agents</a>
        <a href="/offline">/offline</a>
        <a href="/docs">/docs</a>
        <a href="/docs/llms.txt">llms.txt</a>
        <a href="https://github.com/nside/texspace" target="_blank" rel="noopener">github</a>
      </div>
    </div>
  </footer>

  <!-- Cross-Page Cmd+K Search Modal -->
  <div id="docs-search-modal" class="docs-modal-backdrop" hidden role="dialog" aria-modal="true" aria-label="Search documentation">
    <div class="docs-modal">
      <div class="docs-modal-input-row">
        <input id="docs-modal-input" class="docs-modal-input" type="search" placeholder="Search checkout, store locator, enrich, DuckDB, CLI, API..." autocomplete="off" />
        <kbd class="docs-kbd">ESC</kbd>
      </div>
      <div id="docs-modal-results" class="docs-modal-results"></div>
      <div class="docs-modal-foot">
        <span>&#8593;&#8595; navigate &middot; &#8629; open</span>
        <span>{len(MANIFEST)} pages indexed</span>
      </div>
    </div>
  </div>

  <script src="/assets/theme.js?v={JS_THEME_VER}"></script>
  <script type="module" src="/assets/docs.js?v={JS_DOCS_VER}"></script>
</body>
</html>
"""


# ---------------------------------------------------------------------------
# Sitemap & Search Index
# ---------------------------------------------------------------------------

def write_sitemap() -> None:
    today = datetime.date.today().isoformat()
    entries: List[Tuple[str, str, str]] = [
        (f"{SITE_ORIGIN}/", "weekly", "1.0"),
        (f"{SITE_ORIGIN}/docs", "weekly", "0.98"),
    ]
    for spec in MANIFEST:
        if spec.url == "/docs":
            continue
        prio = "0.92" if spec.nav_group == "Use Cases" else "0.85"
        entries.append((f"{SITE_ORIGIN}{spec.url}", "weekly", prio))

    entries.extend([
        (f"{SITE_ORIGIN}/benchmarks", "weekly", "0.97"),
        (f"{SITE_ORIGIN}/how-it-works", "weekly", "0.97"),
        (f"{SITE_ORIGIN}/pricing", "weekly", "0.97"),
        (f"{SITE_ORIGIN}/checkout", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/locator", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/enrich", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/batch", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/agents", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/offline", "weekly", "0.95"),
        (f"{SITE_ORIGIN}/demo", "weekly", "0.9"),
        (f"{SITE_ORIGIN}/setup", "weekly", "0.9"),
        (f"{SITE_ORIGIN}/docs/llms.txt", "weekly", "0.7"),
        (f"{SITE_ORIGIN}/openapi.json", "monthly", "0.6"),
        (f"{SITE_ORIGIN}/llms.txt", "monthly", "0.6"),
    ])

    lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">',
    ]
    for loc, freq, prio in entries:
        lines.extend([
            "  <url>",
            f"    <loc>{loc}</loc>",
            f"    <lastmod>{today}</lastmod>",
            f"    <changefreq>{freq}</changefreq>",
            f"    <priority>{prio}</priority>",
            "  </url>",
        ])
    lines.append("</urlset>\n")
    (SITE_DIR / "sitemap.xml").write_text("\n".join(lines), encoding="utf-8")


def write_docs_llms_txt() -> None:
    """Emit a concise, LLM-friendly directory of all docs, serverless SDK entrypoints, and live prototypes."""
    lines = [
        "# texspace — Serverless Planet-Scale Geocoding (Docs & SDK Directory)",
        "",
        "> MIT-licensed pure-Rust + WebAssembly geocoding engine covering 529.8M global rooftops and 102.8M entities in 18 GB of static TXG v4 files.",
        "> Zero API keys, zero backend servers required, zero customer PII uploaded, permanent data storage permitted.",
        "",
        "## AI Agent Setup (Zero Auth, Zero API Keys)",
        "- Agent Setup Instructions (Markdown): https://texspace.dev/setup",
        "- Official Agent Skill (`SKILL.md`): https://texspace.dev/skill.md (`npx -y skills add nside/texspace --skill texspace -g -y`)",
        "- Hosted Zero-Auth Streamable HTTP MCP: https://texspace.dev/mcp",
        "",
        "## Quick Install & Serverless Entrypoints",
        "- `npm install texspace` (Browser, Cloudflare Workers, Node 18+, Deno, Bun — zero dependencies)",
        "  - `texspace`: `Texspace.open('https://shards.texspace.dev/txg/v4')`, `search()`, `verify()`, `autocomplete()`, `reverse()`, `structured()`, `timezone()`, `lookupLayer()`, `enrich()`, `mountGeoJSON()`, `nearby()`, `batch()`, `TexspaceOffline`",
        "  - `texspace/element`: `<texspace-address-input verify>` drop-in checkout Web Component (auto-fills sibling `<form>` inputs)",
        "  - `texspace/react`: `<TexspaceAddressInput />` & `useTexspace()` (SSR-safe)",
        "  - `texspace/maplibre`: `TexspaceControl` drop-in MapLibre GL JS search & click-to-reverse control",
        "- `cargo install texspace`: CLI (`txg`, `pack-layer`, `pack-overlay`, `pull`, `update`, `batch`, `serve`, `mcp`)",
        "- Public static planet CDN: `https://shards.texspace.dev/txg/v4` (CORS `*`, HTTP 206 Range; `tz.txg`, `layers/us_states.txg`, `layers/world_countries.txg`)",
        "- Self-hosted REST API & OpenAPI: `https://texspace.dev/llms.txt` · `https://texspace.dev/openapi.json`",
        "",
        "## Live Working Prototypes (Zero Servers)",
        "- Benchmarks & 12-Suite Evaluation Scorecard (70 CI-Gated Metrics): https://texspace.dev/benchmarks",
        "- How It Works (Interactive S2 Hilbert Curve & TXG v4 Walkthrough): https://texspace.dev/how-it-works",
        "- Anti-Pricing & 2026 Geocoding/Autocomplete Cost Breakdown: https://texspace.dev/pricing",
        "- Checkout Autocomplete & Verification: https://texspace.dev/checkout",
        "- Store Locators & Nearby Search (mountGeoJSON): https://texspace.dev/locator",
        "- Interactive MapLibre GL + Vector Tiles: https://nside.github.io/texspace/ (and https://texspace.dev/demo)",
        "- Territory & Data Enrichment (Zero PostGIS): https://texspace.dev/enrich",
        "- Private Browser Batch CSV Geocoder (0 rows uploaded): https://texspace.dev/batch",
        "- AI Agents & MCP Tool-Call Simulator: https://texspace.dev/agents",
        "- 100% Air-Gapped Offline Geocoder + 51 Mobile Metro Packs: https://texspace.dev/offline",
        "",
        "## Documentation Pages",
    ]
    for spec in MANIFEST:
        src_path = REPO_ROOT / spec.source
        meta, _ = parse_frontmatter(src_path.read_text(encoding="utf-8"))
        title = spec.title_override or meta.get("title") or spec.nav_label
        desc = spec.description_override or meta.get("description") or ""
        lines.append(f"- [{title}]({SITE_ORIGIN}{spec.url}): {desc}")
    lines.append("")
    (SITE_DIR / "docs" / "llms.txt").write_text("\n".join(lines), encoding="utf-8")


# ---------------------------------------------------------------------------
# Validation Gates (--check)
# ---------------------------------------------------------------------------

def collect_gfm_headings(md_path: Path) -> set[str]:
    raw = md_path.read_text(encoding="utf-8")
    _, body = parse_frontmatter(raw)
    seen: Dict[str, int] = {}
    slugs: set[str] = set()
    in_fence = False
    for line in body.splitlines():
        s = line.strip()
        if s.startswith("```"):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        m = re.match(r"^#{1,6}\s+(.+?)\s*#*\s*$", s)
        if m:
            slugs.add(gfm_slug(m.group(1), seen))
    return slugs


class HtmlIntegrityChecker(HTMLParser):
    def __init__(self) -> None:
        super().__init__()
        self.a_depth = 0
        self.nested_a_errors: List[str] = []
        self.ids: set[str] = set()
        self.hrefs: List[str] = []
        self.has_title = False
        self.has_h1 = False
        self.has_canonical = False
        self.in_body = False
        self.in_code = 0
        self.body_hex_hits: List[str] = []

    def handle_starttag(self, tag: str, attrs: List[Tuple[str, Optional[str]]]) -> None:
        ad = dict(attrs)
        if tag == "body":
            self.in_body = True
        if tag in ("pre", "code", "script", "style"):
            self.in_code += 1
        if tag == "title":
            self.has_title = True
        if tag == "h1":
            self.has_h1 = True
        if tag == "link" and ad.get("rel") == "canonical" and ad.get("href"):
            self.has_canonical = True
        if "id" in ad and ad["id"]:
            self.ids.add(ad["id"])
        if tag == "a":
            if self.a_depth > 0:
                self.nested_a_errors.append(f"Nested <a> inside <a> (href={ad.get('href')})")
            self.a_depth += 1
            if ad.get("href"):
                self.hrefs.append(ad["href"])
        if self.in_body and self.in_code == 0:
            style_attr = ad.get("style") or ""
            for m in re.finditer(r"#[0-9a-fA-F]{3,8}\b", style_attr):
                self.body_hex_hits.append(m.group(0))

    def handle_endtag(self, tag: str) -> None:
        if tag == "a" and self.a_depth > 0:
            self.a_depth -= 1
        if tag in ("pre", "code", "script", "style") and self.in_code > 0:
            self.in_code -= 1
        if tag == "body":
            self.in_body = False


def run_checks() -> List[str]:
    errors: List[str] = []

    # 1. Markdown relative link & GFM anchor check across README.md, js/README.md, TXG_SPEC.md, docs/**/*.md
    md_files = [
        REPO_ROOT / "README.md",
        REPO_ROOT / "js" / "README.md",
        REPO_ROOT / "TXG_SPEC.md",
        *sorted(DOCS_DIR.rglob("*.md")),
    ]
    headings_cache: Dict[Path, set[str]] = {}

    def get_headings(p: Path) -> set[str]:
        if p not in headings_cache:
            headings_cache[p] = collect_gfm_headings(p)
        return headings_cache[p]

    for md_file in md_files:
        raw = md_file.read_text(encoding="utf-8")
        _, body = parse_frontmatter(raw)
        in_fence = False
        for lineno, line in enumerate(body.splitlines(), 1):
            if line.strip().startswith("```"):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            # Strip inline code before scanning links
            clean = re.sub(r"`[^`]+`", "", line)
            for m in re.finditer(r"\[[^\]]+\]\(([^)\s]+)\)", clean):
                href = m.group(1)
                if href.startswith(("http://", "https://", "mailto:", "/")):
                    continue
                if href.startswith("#"):
                    anchor = href[1:]
                    if anchor not in get_headings(md_file):
                        errors.append(f"[MD anchor] {md_file.relative_to(REPO_ROOT)}:{lineno} -> broken #{anchor}")
                    continue
                path_part, frag = (href.split("#", 1) + [None])[:2] if "#" in href else (href, None)
                target = (md_file.parent / path_part).resolve()
                if not target.exists():
                    errors.append(f"[MD link] {md_file.relative_to(REPO_ROOT)}:{lineno} -> missing {href}")
                elif frag and target.suffix == ".md":
                    if frag not in get_headings(target):
                        errors.append(f"[MD link anchor] {md_file.relative_to(REPO_ROOT)}:{lineno} -> missing #{frag} in {target.relative_to(REPO_ROOT)}")

    # 2. Generated HTML integrity (nested <a>, internal /docs routes & anchors, required meta)
    valid_urls = {p.url for p in MANIFEST}
    if (SITE_DIR / "docs" / "llms.txt").exists():
        valid_urls.add("/docs/llms.txt")
    page_ids: Dict[str, set[str]] = {}
    parsed_pages: Dict[str, HtmlIntegrityChecker] = {}

    for spec in MANIFEST:
        out_path = REPO_ROOT / spec.out_file
        if not out_path.exists():
            errors.append(f"[HTML missing] {spec.out_file}")
            continue
        checker = HtmlIntegrityChecker()
        checker.feed(out_path.read_text(encoding="utf-8"))
        page_ids[spec.url] = checker.ids
        parsed_pages[spec.url] = checker
        if not checker.has_title:
            errors.append(f"[HTML] {spec.out_file} missing <title>")
        if not checker.has_h1:
            errors.append(f"[HTML] {spec.out_file} missing <h1>")
        if not checker.has_canonical:
            errors.append(f"[HTML] {spec.out_file} missing canonical link")
        for err in checker.nested_a_errors:
            errors.append(f"[HTML] {spec.out_file}: {err}")
        for hx in checker.body_hex_hits:
            errors.append(f"[Theme] {spec.out_file} has hardcoded inline hex color {hx}")

    for url, checker in parsed_pages.items():
        for href in checker.hrefs:
            if href.startswith("#"):
                frag = href[1:]
                if frag and frag not in page_ids[url]:
                    errors.append(f"[HTML anchor] {url} -> missing #{frag}")
            elif href.startswith("/docs"):
                path_part, frag = (href.split("#", 1) + [None])[:2] if "#" in href else (href, None)
                if path_part not in valid_urls:
                    errors.append(f"[HTML route] {url} -> unknown route {href}")
                elif frag and frag not in page_ids.get(path_part, set()):
                    errors.append(f"[HTML route anchor] {url} -> missing #{frag} on {path_part}")

    # 3. Theme hygiene: zero hardcoded hex colors in site/assets/docs.css
    docs_css = (SITE_DIR / "assets" / "docs.css").read_text(encoding="utf-8")
    css_no_comments = re.sub(r"/\*.*?\*/", "", docs_css, flags=re.S)
    for m in re.finditer(r"#[0-9a-fA-F]{3,8}\b", css_no_comments):
        errors.append(f"[Theme] site/assets/docs.css contains hardcoded hex color {m.group(0)}")

    # 4. Privacy gate: zero occurrences of "mackay"
    scan_paths = [
        REPO_ROOT / "README.md",
        REPO_ROOT / "js" / "README.md",
        *DOCS_DIR.rglob("*.md"),
        *(SITE_DIR / "docs").rglob("*.html"),
        SITE_DIR / "index.html",
        SITE_DIR / "benchmarks.html",
        SITE_DIR / "how-it-works.html",
        SITE_DIR / "pricing.html",
        SITE_DIR / "docs.html",
        SITE_DIR / "docs" / "llms.txt",
        SITE_DIR / "checkout.html",
        SITE_DIR / "batch.html",
        SITE_DIR / "locator.html",
        SITE_DIR / "enrich.html",
        SITE_DIR / "agents.html",
        SITE_DIR / "offline.html",
        SITE_DIR / "assets" / "docs.js",
        SITE_DIR / "assets" / "docs.css",
        SITE_DIR / "assets" / "docs-search-index.json",
    ]
    for sp in scan_paths:
        if sp.exists() and "mackay" in sp.read_text(encoding="utf-8").lower():
            errors.append(f"[Privacy] Forbidden string found in {sp.relative_to(REPO_ROOT)}")

    # 5. Plain-English Jargon Gate on all docs/use-cases/*.md titles & opening preambles
    for uc_file in sorted((DOCS_DIR / "use-cases").glob("*.md")):
        raw = uc_file.read_text(encoding="utf-8")
        meta, body = parse_frontmatter(raw)
        preamble = body.split("\n## ", 1)[0]
        check_blob = f"{meta.get('title', '')}\n{meta.get('description', '')}\n{preamble}"
        for term in BANNED_PREAMBLE_JARGON:
            if re.search(rf"\b{re.escape(term)}\b", check_blob):
                errors.append(
                    f"[Jargon gate] {uc_file.relative_to(REPO_ROOT)} contains '{term}' in title/preamble — keep product use-case openings plain English"
                )

    # 6. Prototype Coverage Gate: every use-case page must declare a valid working prototype URL
    for uc_file in sorted((DOCS_DIR / "use-cases").glob("*.md")):
        meta, _ = parse_frontmatter(uc_file.read_text(encoding="utf-8"))
        d_url = meta.get("demo_url", "").strip()
        d_lbl = meta.get("demo_label", "").strip()
        if not d_url or not d_lbl:
            errors.append(f"[Prototype gate] {uc_file.relative_to(REPO_ROOT)} missing demo_url or demo_label")
            continue
        if d_url.startswith("/") and d_url != "/demo":
            proto_html = SITE_DIR / f"{d_url.lstrip('/')}.html"
            if not proto_html.exists():
                errors.append(f"[Prototype gate] {uc_file.relative_to(REPO_ROOT)} points to missing {proto_html.relative_to(REPO_ROOT)}")

    # 7. Prototype SEO (JSON-LD) & Theme CSS Hygiene Gate across all static landing/prototype pages
    for proto_name in ["demo.html", "benchmarks.html", "how-it-works.html", "pricing.html", "checkout.html", "locator.html", "enrich.html", "batch.html", "agents.html", "offline.html"]:
        p_path = SITE_DIR / proto_name
        if not p_path.exists():
            errors.append(f"[Prototype SEO] Missing site/{proto_name}")
            continue
        txt = p_path.read_text(encoding="utf-8")
        ld_blocks = re.findall(r'<script type="application/ld\+json">(.*?)</script>', txt, flags=re.S)
        if not ld_blocks:
            errors.append(f"[Prototype SEO] site/{proto_name} missing JSON-LD structured data")
        for idx_ld, blk in enumerate(ld_blocks):
            try:
                json.loads(blk)
            except json.JSONDecodeError as exc:
                errors.append(f"[Prototype SEO] site/{proto_name} JSON-LD #{idx_ld} invalid JSON: {exc}")
        for m_st in re.finditer(r"<style>(.*?)</style>", txt, flags=re.S):
            css_clean = re.sub(r"/\*.*?\*/", "", m_st.group(1), flags=re.S)
            for m_hx in re.finditer(r"#[0-9a-fA-F]{3,8}\b", css_clean):
                errors.append(f"[Prototype Theme] site/{proto_name} has hardcoded CSS hex color {m_hx.group(0)}")

    # 8. Primary Top-Nav, Brand, CTA & Footer Consistency Gate across every top-level site page
    expected_nav = [
        ("/benchmarks", "Benchmarks"),
        ("/how-it-works", "How It Works"),
        ("/pricing", "Pricing"),
        ("/checkout", "Prototypes"),
        ("/docs", "Docs"),
        ("https://github.com/nside/texspace", "GitHub"),
    ]
    expected_footer = [
        ("/", "home"),
        ("/benchmarks", "/benchmarks"),
        ("/how-it-works", "/how-it-works"),
        ("/pricing", "/pricing"),
        ("/checkout", "/checkout"),
        ("/locator", "/locator"),
        ("/enrich", "/enrich"),
        ("/batch", "/batch"),
        ("/agents", "/agents"),
        ("/offline", "/offline"),
        ("/docs", "/docs"),
        ("/docs/llms.txt", "llms.txt"),
        ("https://github.com/nside/texspace", "github"),
    ]
    nav_pages = [
        "index.html",
        "demo.html",
        "benchmarks.html",
        "how-it-works.html",
        "pricing.html",
        "docs.html",
        "checkout.html",
        "locator.html",
        "enrich.html",
        "batch.html",
        "agents.html",
        "offline.html",
    ]
    for page_name in nav_pages:
        p_path = SITE_DIR / page_name
        if not p_path.exists():
            continue
        raw_html = p_path.read_text(encoding="utf-8")
        m_nav = re.search(r'<nav class="nav"[^>]*>(.*?)</nav>', raw_html, flags=re.S)
        if not m_nav:
            errors.append(f"[Top Nav] site/{page_name} missing <nav class=\"nav\">")
            continue
        found_items = [
            (href.strip(), re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", "", lbl))).strip())
            for href, lbl in re.findall(r'<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>', m_nav.group(1), flags=re.S)
        ]
        if found_items != expected_nav:
            errors.append(f"[Top Nav] site/{page_name} nav drift: {found_items} != {expected_nav}")
        m_brand = re.search(r'<span[^>]*class="brand-ver mono"[^>]*>(.*?)</span>', raw_html, flags=re.S)
        if not m_brand or m_brand.group(1).strip() != "v1.0.0":
            errors.append(f"[Top Nav] site/{page_name} brand-ver drift: {m_brand.group(1).strip() if m_brand else None}")
        if 'href="/demo" class="btn btn-primary btn-sm"' not in raw_html:
            errors.append(f"[Top Nav] site/{page_name} missing unified Map Demo CTA in header-actions")
        if page_name == "demo.html":
            continue
        m_ftr = re.search(r'<div class="footer-links[^"]*"[^>]*>(.*?)</div>', raw_html, flags=re.S)
        found_footer = [
            (href.strip(), re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", "", lbl))).strip())
            for href, lbl in re.findall(r'<a[^>]*href="([^"]+)"[^>]*>(.*?)</a>', m_ftr.group(1), flags=re.S)
        ] if m_ftr else []
        if found_footer != expected_footer:
            errors.append(f"[Footer] site/{page_name} footer drift: {found_footer} != {expected_footer}")

    # 9. Immutable Cache-Buster Sync Gate across HTML entrypoints, JS/SDK, warmer scripts & Pages CI
    entry_re = re.compile(r'<script[^>]+src="[^"]*assets/(app|demo|batch|checkout|docs)\.js(?:\?v=(\d+))?"')
    asset_re = re.compile(
        r'(?:wasm/texspace_wasm(?:_bg)?\.(?:js|wasm)|sdk/(?:index|element|maplibre)\.js|(?:\./|\.\./)+(?:index|element|maplibre)\.js)(?:\?v=(\d+))?'
    )
    for html_path in sorted(SITE_DIR.rglob("*.html")):
        rel_html = html_path.relative_to(REPO_ROOT).as_posix()
        raw_html = html_path.read_text(encoding="utf-8")
        for m in entry_re.finditer(raw_html):
            ver = m.group(2)
            if ver != WASM_SDK_VER:
                errors.append(
                    f"[Cache Buster] {rel_html} loads assets/{m.group(1)}.js with v={ver!r} (expected v={WASM_SDK_VER!r})"
                )
        # Inspect executable <link> and <script type="module"> tags only (skip code examples inside <pre>/<code>).
        cleaned_html = re.sub(r"<(pre|code)\b[^>]*>.*?</\1>", "", raw_html, flags=re.S | re.I)
        for m_tag in re.finditer(r'<(?:link\b[^>]+href="[^"]+"|script\b[^>]*type="module"[^>]*>.*?</script>)', cleaned_html, flags=re.S | re.I):
            for m in asset_re.finditer(m_tag.group(0)):
                ver = m.group(1)
                if ver != WASM_SDK_VER:
                    errors.append(
                        f"[Cache Buster] {rel_html} references {m.group(0)!r} (expected ?v={WASM_SDK_VER})"
                    )

    checked_files: List[Path] = []
    for folder in (SITE_DIR / "assets", SITE_DIR / "sdk"):
        if folder.exists():
            checked_files.extend(sorted(folder.rglob("*.js")))
    for extra in (
        REPO_ROOT / "scripts" / "warm_demos.mjs",
        REPO_ROOT / "scripts" / "warm_demos_eu.sh",
    ):
        if extra.exists():
            checked_files.append(extra)
    for fpath in checked_files:
        rel = fpath.relative_to(REPO_ROOT).as_posix()
        txt = fpath.read_text(encoding="utf-8")
        # Ignore comments so JSDoc usage examples do not trigger false positives.
        for m in asset_re.finditer(txt):
            line_start = txt.rfind("\n", 0, m.start()) + 1
            line_prefix = txt[line_start:m.start()].lstrip()
            if line_prefix.startswith(("//", "*", "/*", "#")) or "fileURLToPath(" in line_prefix:
                continue
            ver = m.group(1)
            if ver != WASM_SDK_VER:
                errors.append(
                    f"[Cache Buster] {rel} references {m.group(0)!r} (expected ?v={WASM_SDK_VER})"
                )

    pages_yml = REPO_ROOT / ".github" / "workflows" / "pages.yml"
    if pages_yml.exists():
        ptxt = pages_yml.read_text(encoding="utf-8")
        for m in re.finditer(r'\?v=(\d+)', ptxt):
            if m.group(1) != WASM_SDK_VER:
                errors.append(
                    f"[Cache Buster] .github/workflows/pages.yml uses ?v={m.group(1)} (expected ?v={WASM_SDK_VER})"
                )

    return errors


# ---------------------------------------------------------------------------
# Build Entrypoint
# ---------------------------------------------------------------------------

def build_all() -> int:
    search_index: List[Dict[str, str]] = []
    (SITE_DIR / "docs" / "reference").mkdir(parents=True, exist_ok=True)

    for idx, spec in enumerate(MANIFEST):
        src_path = REPO_ROOT / spec.source
        raw = src_path.read_text(encoding="utf-8")
        meta, body = parse_frontmatter(raw)
        replaces = meta.get("replaces")

        compiled = compile_markdown(
            body,
            spec.source,
            replaces_banner=replaces,
            demo_url=meta.get("demo_url"),
            demo_label=meta.get("demo_label"),
        )
        out_html = render_page_html(spec, idx, meta, compiled)

        out_path = REPO_ROOT / spec.out_file
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(out_html, encoding="utf-8")

        page_title = spec.title_override or meta.get("title") or compiled.h1_text or spec.nav_label
        page_desc = spec.description_override or meta.get("description") or ""

        # Page-level index record
        search_index.append({
            "url": spec.url,
            "title": page_title,
            "pageTitle": page_title,
            "group": spec.nav_group,
            "text": page_desc[:260],
        })

        # Section-level index records (h2 / h3)
        for sec_id, sec_title, sec_body in compiled.sections_text:
            if not sec_id or not sec_title:
                continue
            search_index.append({
                "url": f"{spec.url}#{sec_id}",
                "title": sec_title,
                "pageTitle": page_title,
                "group": spec.nav_group,
                "text": sec_body[:260],
            })

    index_path = SITE_DIR / "assets" / "docs-search-index.json"
    index_path.write_text(
        json.dumps(search_index, ensure_ascii=False, separators=(",", ":")),
        encoding="utf-8",
    )
    write_sitemap()
    write_docs_llms_txt()
    skill_src = REPO_ROOT / "skills" / "texspace" / "SKILL.md"
    if skill_src.exists():
        (SITE_DIR / "skill.md").write_text(skill_src.read_text(encoding="utf-8"), encoding="utf-8")
    return len(search_index)


def main() -> int:
    parser = argparse.ArgumentParser(description="Build texspace multi-page developer documentation.")
    parser.add_argument("--check", action="store_true", help="Run all link, anchor, HTML, theme, privacy, and jargon gates after building.")
    args = parser.parse_args()

    entries = build_all()
    print(f"Built {len(MANIFEST)} documentation pages + {entries} search index entries + site/sitemap.xml.")

    if args.check:
        errors = run_checks()
        if errors:
            print(f"\nFAILED {len(errors)} validation check(s):", file=sys.stderr)
            for e in errors:
                print(f"  - {e}", file=sys.stderr)
            return 1
        print("All 9 validation gates PASSED (MD links/anchors, HTML integrity, Theme tokens, Privacy, Jargon gate, Prototype coverage, Prototype JSON-LD/CSS, Top-Nav consistency, Immutable cache-busters).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
