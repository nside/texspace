#!/usr/bin/env node
/**
 * Keep ALL texspace serverless demo examples warm in Cloudflare's edge/upper-tier CDN cache
 * (`https://shards.texspace.dev/txg/v4`) and optionally warm `https://api.texspace.dev` + static WASM assets.
 *
 * Covers every interactive prototype & docs sandbox on `texspace.dev`:
 *   - `/` (TXG workbench, API Search, Verify, Reverse, GeoIP, Timezone)
 *   - `/checkout` (all 5 checkout samples: search + verify)
 *   - `/locator` (all 5 presets including public transit nearby)
 *   - `/enrich` (all 6 global points: reverse + timezone + us_states.txg + world_countries.txg)
 *   - `/batch` (all 16 sample CSV rows + timezones)
 *   - `/agents` (all 4 MCP agent scenarios: compact + full GeoJSON)
 *   - `/offline` (sf_city.txw.zst + mobile/latest.json catalog)
 *   - `/docs/*` (embedded search, typo, autocomplete, verify, enrich, nearby sandboxes)
 *   - `examples/maplibre-pmtiles/` (GitHub Pages map demo chips)
 *
 * Also acts as a live production canary verifying every demo chip & batch sample resolves cleanly.
 *
 * Usage:
 *   node scripts/warm_demos.mjs [--mode=quick|full] [--include-api] [--base-url=...] [--api-base=...] [--site-url=...]
 */

import { Texspace } from "../js/index.js";

const args = new Map();
for (const raw of process.argv.slice(2)) {
  if (raw.startsWith("--")) {
    const eq = raw.indexOf("=");
    if (eq >= 0) args.set(raw.slice(2, eq), raw.slice(eq + 1));
    else args.set(raw.slice(2), "true");
  }
}

const BASE_URL = (args.get("base-url") || "https://shards.texspace.dev/txg/v4").replace(/\/+$/, "");
const API_BASE = (args.get("api-base") || "https://api.texspace.dev").replace(/\/+$/, "");
const SITE_URL = (args.get("site-url") || "https://texspace.dev").replace(/\/+$/, "");
const MODE = args.get("mode") || "full";
const INCLUDE_API = args.get("include-api") === "true";
const STRICT = args.get("strict") !== "false";

// Interactive demo chips from `/`, `/checkout`, `/locator`, `/docs/*`, & GitHub Pages
const QUICK_SEARCH_DEMOS = [
  { q: "10 Downing Street, London, SW1A 2AA", expect: "london" },
  { q: "10 Downing Street, London", expect: "london" },
  { q: "4865 Mission St Apt 4B, San Francisco, CA 94112", expect: "san francisco" },
  { q: "4865 Mission St, San Francisco, CA 94112", expect: "san francisco" },
  { q: "4865 Mission St Apt 4B 94112 Oakland", expect: "san francisco" },
  { q: "2750 Middlefield Rd, Palo Alto, CA 94306", expect: "palo alto" },
  { q: "2750 Middlefield Rd, Palo Alto, CA", expect: "palo alto" },
  { q: "4865 Mision St, San Francisco, CA 94112", expect: "san francisco" },
  { q: "10 Dwoning Street, London", expect: "london" },
  { q: "California", expect: "california" },
  { q: "France", expect: "france" },
  { q: "Paris", expect: "paris" },
  { q: "London", expect: "london" },
  { q: "New York", expect: "new york" },
  { q: "Berlin", expect: "berlin" },
  { q: "Tokyo", expect: "" },
  { q: "Chicago", expect: "chicago" },
  { q: "YUL", expect: "trudeau" },
  { q: "H3B 2Y5", expect: "h3b2y5" },
];

// Additional sample CSV rows from `https://texspace.dev/batch`
const BATCH_SEARCH_DEMOS = [
  { q: "1735 Market St, Philadelphia, PA 19103", expect: "market" },
  { q: "11350 W Civic Center Dr, Avondale, AZ 85323", expect: "avondale" },
  { q: "1012 JS", expect: "1012js" },
  { q: "Avenida Paulista 1578, São Paulo 01310-200", expect: "paulista" },
  { q: "Friedrichstraße 43, Berlin", expect: "berlin" },
  { q: "150-0001", expect: "150-0001" },
  { q: "YQB", expect: "québec" },
  { q: "SFO", expect: "san francisco" },
  { q: "Montreal", expect: "montréal" },
];

// Verify & autocomplete demos from `/checkout` and `/docs/*`
const VERIFY_DEMOS = [
  { q: "4865 Mission St Apt 4B, San Francisco, CA 94112" },
  { q: "4865 Mission St Apt 4B 94112 Oakland" },
  { q: "10 Downing Street, London, SW1A 2AA" },
  { q: "2750 Middlefield Rd, Palo Alto, CA 94306" },
  { q: "H3B 2Y5" },
];

const AUTOCOMPLETE_DEMOS = [
  { q: "2750 Mid" },
  { q: "4865 Miss" },
];

// Relational nearby demos from `/locator` & `/docs/store-locators`
const NEARBY_DEMOS = [
  { label: "London stations 2km", query: "stations within 2km of 10 Downing Street, London", radius_m: 2000, includePlanet: true },
  { label: "SF warehouses 2km", query: "warehouses within 2km of 4865 Mission St, San Francisco, CA 94112", radius_m: 2000, includePlanet: true },
  { label: "Palo Alto chargers 3km", query: "chargers within 3km of 2750 Middlefield Rd, Palo Alto, CA", radius_m: 3000, includePlanet: true },
];

// Reverse queries (SF workbench chip + S2/H3 cell click reverse enrichments)
const REVERSE_DEMOS = [
  { label: "SF reverse chip", lat: 37.7485, lon: -122.502 },
  { label: "s2:80858014 reverse", lat: 37.7717, lon: -122.4167 },
  { label: "h3:8928308280fffff reverse", lat: 37.775, lon: -122.419 },
];

// Territory enrichment demos from `/enrich` & `/docs/territory-enrichment`
// Warms reverse blocks + tz.txg + layers/us_states.txg + layers/world_countries.txg!
const ENRICH_LAYERS = ["layers/us_states.txg", "layers/world_countries.txg"];
const ENRICH_DEMOS = [
  { label: "Palo Alto (Inside Zone)", lat: 37.43296, lon: -122.1291, expectTz: "America/Los_Angeles" },
  { label: "SFO Airport (Exclusion Hole)", lat: 37.619, lon: -122.375, expectTz: "America/Los_Angeles" },
  { label: "San Francisco, CA", lat: 37.72047, lon: -122.43765, expectTz: "America/Los_Angeles" },
  { label: "New York, NY", lat: 40.7484, lon: -73.9857, expectTz: "America/New_York" },
  { label: "London, UK", lat: 51.50334, lon: -0.1274, expectTz: "Europe/London" },
  { label: "Tokyo, JP", lat: 35.6762, lon: 139.6503, expectTz: "Asia/Tokyo" },
];

// Representative `tz.txg` points (inspector + batch sample regions)
const TZ_DEMOS = [
  { label: "San Francisco", lat: 37.7749, lon: -122.4194, expect: "America/Los_Angeles" },
  { label: "London", lat: 51.5034, lon: -0.1276, expect: "Europe/London" },
  { label: "Paris", lat: 48.8566, lon: 2.3522, expect: "Europe/Paris" },
  { label: "Montreal", lat: 45.5017, lon: -73.5673, expect: "America/Toronto" },
  { label: "Berlin", lat: 52.52, lon: 13.405, expect: "Europe/Berlin" },
  { label: "Tokyo", lat: 35.6762, lon: 139.6503, expect: "Asia/Tokyo" },
  { label: "Sao Paulo", lat: -23.5614, lon: -46.6559, expect: "America/Sao_Paulo" },
];

// Static manifests & WASM assets
const STATIC_ASSET_URLS = [
  "https://shards.texspace.dev/mobile/latest.json",
  `${SITE_URL}/wasm/texspace_wasm_bg.wasm?v=31`,
  `${SITE_URL}/wasm/texspace_wasm.js?v=31`,
  `${SITE_URL}/wasm/sf_city.txw.zst`,
];

// Hosted API workbench tabs on `/` + all 4 scenarios on `/agents`
const API_DEMOS = [
  "/health",
  "/v1/search?text=10+Downing+Street,+London&format=compact&size=2",
  "/v1/search?text=4865+Mission+St+Apt+4B,+San+Francisco,+CA+94112&format=compact&size=2",
  "/v1/search?text=California&format=compact&size=2",
  "/v1/search?text=France&format=compact&size=2",
  "/v1/search?text=10+Dwoning+Street,+Lnodon&size=3&format=compact",
  "/v1/search?text=10+Dwoning+Street,+Lnodon&size=3",
  "/v1/verify?text=1735+Market+Street,+52nd+Floor+Philadelphia+PA+19103",
  "/v1/verify?text=4865+Mission+St+94112+Oakland",
  "/v1/verify?text=4865+Mission+St+Apt+4B+94112+Oakland",
  "/v1/search?text=4865+Mission+St+Apt+4B+94112+Oakland&size=3",
  "/v1/verify?text=Marienplatz+8,+80331+M%C3%BCnchen",
  "/v1/nearby?q=hospitals+within+4km+of+SFO&size=3&format=compact",
  "/v1/nearby?q=hospitals+within+4km+of+SFO&size=3",
  "/v1/reverse?point.lat=51.5034&point.lon=-0.1276&format=compact&size=2",
  "/v1/reverse?point.lat=37.72047&point.lon=-122.43765&format=compact&size=2",
  "/v1/reverse?point.lat=48.8566&point.lon=2.3522&format=compact&size=2",
  "/v1/geoip?ip=8.8.8.8",
  "/v1/geoip?ip=1.1.1.1",
  "/v1/timezone?location=37.7749,-122.4194",
  "/v1/timezone?location=27.7172,85.3240",
  "/v1/timezone?location=-33.8688,151.2093",
];

let totalReqs = 0;
let totalBytes = 0;
const cfStatuses = new Map();
const cfPops = new Set();
let failures = 0;

// Notice: `cache: false` so every unique byte range actually traverses Cloudflare CDN edge.
// Within one `Texspace` instance, WASM's in-memory block cache avoids re-fetching identical ranges twice
// in the same run while still warming every distinct range needed across all demo examples.
const geo = await Texspace.open(BASE_URL, {
  cache: false,
  transport: async (req) => {
    const url = `${BASE_URL}/${req.path}`;
    const end = req.offset + req.len - 1;
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        const resp = await fetch(url, {
          headers: {
            Range: `bytes=${req.offset}-${end}`,
            "User-Agent": "texspace-demo-warmer/1.1",
          },
        });
        if (resp.status !== 206 && resp.status !== 200) {
          throw new Error(`HTTP ${resp.status} for ${req.path} bytes=${req.offset}-${end}`);
        }
        const buf = new Uint8Array(await resp.arrayBuffer());
        totalReqs += 1;
        totalBytes += buf.byteLength;
        const cf = resp.headers.get("cf-cache-status") || "NONE";
        cfStatuses.set(cf, (cfStatuses.get(cf) || 0) + 1);
        const ray = resp.headers.get("cf-ray");
        if (ray && ray.includes("-")) cfPops.add(ray.split("-").pop());
        return buf;
      } catch (err) {
        if (attempt === 1) throw err;
      }
    }
  },
});

const t0 = performance.now();
console.log(`Warming TXG v4 demos (${MODE}) against ${BASE_URL}...`);

// 1. Initial map mount prefetch (SF viewport)
try {
  const pf = await geo.prefetch(37.7749, -122.4194);
  console.log(`  [OK] prefetch   | ${String(Math.round(pf.elapsed_ms)).padStart(4)}ms | shard=${pf.shard_id}`);
} catch (err) {
  failures++;
  console.error(`  [FAIL] prefetch | ${err.message}`);
}

// 2. Forward search demos
const searches = MODE === "quick" ? QUICK_SEARCH_DEMOS : [...QUICK_SEARCH_DEMOS, ...BATCH_SEARCH_DEMOS];
for (const item of searches) {
  const reqsBefore = totalReqs;
  try {
    const resp = await geo.search(item.q, { limit: 3 });
    const top = resp.results?.[0];
    const ok = top && (!item.expect || top.label.toLowerCase().includes(item.expect));
    if (!ok) {
      failures++;
      console.error(`  [FAIL] search   | ${item.q} -> ${top ? top.label : "NO HIT"} (expected "${item.expect}")`);
    } else {
      console.log(
        `  [OK] search     | ${String(Math.round(resp.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.q.padEnd(46)} -> ${top.label}`
      );
    }
  } catch (err) {
    failures++;
    console.error(`  [FAIL] search   | ${item.q} -> ${err.message}`);
  }
}

// 3. Checkout verify & autocomplete demos
for (const item of VERIFY_DEMOS) {
  const reqsBefore = totalReqs;
  try {
    const resp = await geo.verify(item.q);
    console.log(
      `  [OK] verify     | ${String(Math.round(resp.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.q.padEnd(46)} -> ${resp.status}`
    );
  } catch (err) {
    failures++;
    console.error(`  [FAIL] verify   | ${item.q} -> ${err.message}`);
  }
}

if (MODE !== "quick") {
  for (const item of AUTOCOMPLETE_DEMOS) {
    const reqsBefore = totalReqs;
    try {
      const resp = await geo.autocomplete(item.q, { limit: 4 });
      console.log(
        `  [OK] autocomp   | ${String(Math.round(resp.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.q.padEnd(46)} -> ${resp.results?.length || 0} hits`
      );
    } catch (err) {
      failures++;
      console.error(`  [FAIL] autocomp | ${item.q} -> ${err.message}`);
    }
  }
}

// 4. Nearby / locator demos
const nearbyList = MODE === "quick" ? NEARBY_DEMOS.slice(0, 1) : NEARBY_DEMOS;
for (const item of nearbyList) {
  const reqsBefore = totalReqs;
  try {
    const resp = await geo.nearby(item.query, {
      radius_m: item.radius_m,
      limit: 10,
      includePlanet: item.includePlanet,
      includeOverlays: true,
    });
    console.log(
      `  [OK] nearby     | ${String(Math.round(resp.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.label.padEnd(46)} -> ${resp.results?.length || 0} hits`
    );
  } catch (err) {
    failures++;
    console.error(`  [FAIL] nearby   | ${item.label} -> ${err.message}`);
  }
}

// 5. Reverse demos
for (const item of REVERSE_DEMOS) {
  const reqsBefore = totalReqs;
  try {
    const resp = await geo.reverse(item.lat, item.lon, { limit: 1 });
    const top = resp.results?.[0];
    if (!top) {
      failures++;
      console.error(`  [FAIL] reverse  | ${item.label} -> NO HIT`);
    } else {
      console.log(
        `  [OK] reverse    | ${String(Math.round(resp.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.label.padEnd(46)} -> ${top.label}`
      );
    }
  } catch (err) {
    failures++;
    console.error(`  [FAIL] reverse  | ${item.label} -> ${err.message}`);
  }
}

// 6. Enrich demos (reverse + tz.txg + us_states.txg + world_countries.txg)
const enrichList = MODE === "quick" ? ENRICH_DEMOS.slice(0, 3) : ENRICH_DEMOS;
for (const item of enrichList) {
  const reqsBefore = totalReqs;
  try {
    const res = await geo.enrich(item.lat, item.lon, {
      reverse: true,
      timezone: true,
      spatial: false,
      layers: ENRICH_LAYERS,
      includeGeometry: true,
    });
    const tzid = res.timezone?.tzid;
    if (item.expectTz && tzid !== item.expectTz) {
      failures++;
      console.error(`  [FAIL] enrich   | ${item.label} -> tz=${tzid} (expected ${item.expectTz})`);
    } else {
      const country = res.layers?.world_countries?.[0]?.id || "—";
      const state = res.layers?.us_states?.[0]?.id || "—";
      console.log(
        `  [OK] enrich     | ${String(Math.round(res.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.label.padEnd(46)} -> ${tzid} (${state} / ${country})`
      );
    }
  } catch (err) {
    failures++;
    console.error(`  [FAIL] enrich   | ${item.label} -> ${err.message}`);
  }
}

// 7. Timezone (`tz.txg`) demos
const tzList = MODE === "quick" ? TZ_DEMOS.slice(0, 4) : TZ_DEMOS;
for (const item of tzList) {
  const reqsBefore = totalReqs;
  try {
    const tz = await geo.timezone(item.lat, item.lon);
    if (!tz?.tzid || (item.expect && tz.tzid !== item.expect)) {
      failures++;
      console.error(`  [FAIL] timezone | ${item.label} -> ${tz?.tzid} (expected ${item.expect})`);
    } else {
      console.log(
        `  [OK] timezone   | ${String(Math.round(tz.elapsed_ms)).padStart(4)}ms | ${String(totalReqs - reqsBefore).padStart(3)} reqs | ${item.label.padEnd(46)} -> ${tz.tzid} (${tz.utc_offset})`
      );
    }
  } catch (err) {
    failures++;
    console.error(`  [FAIL] timezone | ${item.label} -> ${err.message}`);
  }
}

geo.free();

// 8. Static catalogs & WASM/offline assets
console.log("\nWarming static catalogs & WASM assets...");
for (const url of STATIC_ASSET_URLS) {
  const at0 = performance.now();
  try {
    const resp = await fetch(url, {
      headers: { "User-Agent": "texspace-demo-warmer/1.1" },
    });
    const dt = Math.round(performance.now() - at0);
    if (!resp.ok) {
      failures++;
      console.error(`  [FAIL] asset    | HTTP ${resp.status} | ${url}`);
    } else {
      const buf = await resp.arrayBuffer();
      const cf = resp.headers.get("cf-cache-status") || "NONE";
      console.log(
        `  [OK] asset      | ${String(dt).padStart(4)}ms | ${(buf.byteLength / 1024).toFixed(0).padStart(4)} KB | CF=${cf.padEnd(7)} | ${url}`
      );
    }
  } catch (err) {
    failures++;
    console.error(`  [FAIL] asset    | ${url} -> ${err.message}`);
  }
}

// 9. Optional hosted API workbench + /agents routes
if (INCLUDE_API) {
  console.log(`\nWarming hosted API routes against ${API_BASE}...`);
  for (const path of API_DEMOS) {
    const at0 = performance.now();
    try {
      const resp = await fetch(`${API_BASE}${path}`, {
        headers: { "User-Agent": "texspace-demo-warmer/1.1" },
      });
      const dt = Math.round(performance.now() - at0);
      if (!resp.ok) {
        failures++;
        console.error(`  [FAIL] api      | HTTP ${resp.status} | ${path}`);
      } else {
        await resp.arrayBuffer();
        console.log(`  [OK] api        | ${String(dt).padStart(4)}ms | HTTP ${resp.status} | ${path}`);
      }
    } catch (err) {
      failures++;
      console.error(`  [FAIL] api      | ${path} -> ${err.message}`);
    }
  }
}

const totalMs = Math.round(performance.now() - t0);
const cfSummary = [...cfStatuses.entries()].map(([k, v]) => `${k}=${v}`).join(" ");
const popSummary = [...cfPops].join(",") || "unknown";
console.log(
  `\nSummary: PoP=[${popSummary}] | ${totalReqs} HTTP 206 reqs | ${(totalBytes / 1024 / 1024).toFixed(2)} MB | CF=[${cfSummary}] | ${totalMs} ms | failures=${failures}`
);

if (STRICT && failures > 0) {
  process.exit(1);
}
