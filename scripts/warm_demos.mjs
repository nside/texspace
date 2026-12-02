#!/usr/bin/env node
/**
 * Keep all texspace serverless demo examples warm in Cloudflare's edge/upper-tier CDN cache
 * (`https://shards.texspace.dev/txg/v2`) and optionally warm `https://api.texspace.dev`.
 *
 * Also acts as a live production canary verifying every demo chip & batch sample resolves cleanly.
 *
 * Usage:
 *   node scripts/warm_demos.mjs [--mode=quick|full] [--include-api] [--base-url=...] [--api-base=...]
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

const BASE_URL = (args.get("base-url") || "https://shards.texspace.dev/txg/v2").replace(/\/+$/, "");
const API_BASE = (args.get("api-base") || "https://api.texspace.dev").replace(/\/+$/, "");
const MODE = args.get("mode") || "full";
const INCLUDE_API = args.get("include-api") === "true";
const STRICT = args.get("strict") !== "false";

// Interactive demo chips from `https://nside.github.io/texspace/`, `https://texspace.dev/`, & `https://texspace.dev/checkout`
const QUICK_SEARCH_DEMOS = [
  { q: "10 Downing Street, London, SW1A 2AA", expect: "london" },
  { q: "4865 Mission St Apt 4B, San Francisco, CA 94112", expect: "san francisco" },
  { q: "4865 Mission St Apt 4B 94112 Oakland", expect: "san francisco" },
  { q: "2750 Middlefield Rd, Palo Alto, CA 94306", expect: "palo alto" },
  { q: "California", expect: "california" },
  { q: "France", expect: "france" },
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

// Reverse queries (SF workbench chip + S2/H3 cell click reverse enrichments)
const REVERSE_DEMOS = [
  { label: "SF reverse chip", lat: 37.7485, lon: -122.502 },
  { label: "s2:80858014 reverse", lat: 37.7717, lon: -122.4167 },
  { label: "h3:8928308280fffff reverse", lat: 37.775, lon: -122.419 },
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

// Hosted API workbench tabs on `https://texspace.dev/`
const API_DEMOS = [
  "/health",
  "/v1/search?text=10+Downing+Street,+London&format=compact&size=2",
  "/v1/search?text=4865+Mission+St+Apt+4B,+San+Francisco,+CA+94112&format=compact&size=2",
  "/v1/search?text=California&format=compact&size=2",
  "/v1/verify?text=1735+Market+Street,+52nd+Floor+Philadelphia+PA+19103",
  "/v1/verify?text=4865+Mission+St+94112+Oakland",
  "/v1/verify?text=Marienplatz+8,+80331+M%C3%BCnchen",
  "/v1/reverse?point.lat=51.5034&point.lon=-0.1276&format=compact&size=2",
  "/v1/reverse?point.lat=37.72047&point.lon=-122.43765&format=compact&size=2",
  "/v1/geoip?ip=8.8.8.8",
  "/v1/timezone?location=37.7749,-122.4194",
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
            "User-Agent": "texspace-demo-warmer/1.0",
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
console.log(`Warming TXG v2 demos (${MODE}) against ${BASE_URL}...`);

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

// 3. Reverse demos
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

// 4. Timezone (`tz.txg`) demos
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

// 5. Optional hosted API workbench warming
if (INCLUDE_API) {
  console.log(`\nWarming hosted API workbench routes against ${API_BASE}...`);
  for (const path of API_DEMOS) {
    const at0 = performance.now();
    try {
      const resp = await fetch(`${API_BASE}${path}`, {
        headers: { "User-Agent": "texspace-demo-warmer/1.0" },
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
