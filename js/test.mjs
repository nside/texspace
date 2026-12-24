import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { Texspace, TexspaceOffline } from "./index.js";
import { TexspaceControl } from "./maplibre.js";
import {
  TexspaceAddressInputElement,
  autofillFormFields,
  defineTexspaceAddressInput,
  extractAddressDetail,
  resolveGeoipFocus,
} from "./element.js";

const planetDir = path.resolve("../data/txg_planet_v4");
const sfPack = path.resolve("../site/wasm/sf_city.txw.zst");
const cliBin = path.resolve("../target/release/texspace");
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "texspace_sdk_test_"));

// Pack temporary TXGL polygon layer & TXGO private overlay archives for end-to-end HTTP 206 tests.
const testLayerGeojson = path.join(tmpDir, "zones.geojson");
const testLayerTxg = path.join(tmpDir, "zones.txg");
fs.writeFileSync(
  testLayerGeojson,
  JSON.stringify({
    type: "FeatureCollection",
    features: [
      {
        type: "Feature",
        properties: { zone_id: "SF-DELIVERY-A", sla_mins: 20, tier: "express" },
        geometry: {
          type: "Polygon",
          coordinates: [
            [
              [-122.46, 37.70],
              [-122.41, 37.70],
              [-122.41, 37.74],
              [-122.46, 37.74],
              [-122.46, 37.70],
            ],
            [
              [-122.43, 37.705],
              [-122.42, 37.705],
              [-122.42, 37.712],
              [-122.43, 37.712],
              [-122.43, 37.705],
            ],
          ],
        },
      },
    ],
  })
);

const testOverlayCsv = path.join(tmpDir, "acme_sites.csv");
const testOverlayTxg = path.join(tmpDir, "acme_sites.txg");
fs.writeFileSync(
  testOverlayCsv,
  [
    "id,name,category,address,lat,lon,chargers",
    'EV-PA-01,Acme Palo Alto Superhub,charger,"2750 Middlefield Rd, Palo Alto, CA",37.4342,-122.1325,16',
    'WH-SF-02,Acme Excelsior Depot,warehouse,"4850 Mission St, San Francisco, CA",37.7209,-122.4371,8',
  ].join("\n")
);

const hasCli = fs.existsSync(cliBin);
if (hasCli) {
  execFileSync(cliBin, [
    "pack-layer",
    "-i",
    testLayerGeojson,
    "--name",
    "sf_delivery",
    "--id-prop",
    "zone_id",
    "-o",
    testLayerTxg,
  ]);
  execFileSync(cliBin, [
    "pack-overlay",
    "-i",
    testOverlayCsv,
    "--name",
    "acme_static",
    "-o",
    testOverlayTxg,
  ]);
}

// 1. Start a dumb static-only HTTP server supporting ONLY `Range: bytes=start-end` (206 Partial Content).
let totalReqs = 0;
let totalBytes = 0;
const server = http.createServer((req, res) => {
  const rel = req.url.split("?")[0].replace(/^\/+/, "");
  const full = rel.startsWith("_tmp/")
    ? path.join(tmpDir, rel.slice(5))
    : path.join(planetDir, rel);
  if (!fs.existsSync(full)) {
    res.writeHead(404);
    res.end();
    return;
  }
  const stat = fs.statSync(full);
  const m = /bytes=(\d+)-(\d*)/.exec(req.headers.range || "");
  const start = m ? parseInt(m[1], 10) : 0;
  const end = Math.min(m && m[2] ? parseInt(m[2], 10) : stat.size - 1, stat.size - 1);
  const len = end - start + 1;
  totalReqs++;
  totalBytes += len;
  res.writeHead(206, {
    "Content-Range": `bytes ${start}-${end}/${stat.size}`,
    "Accept-Ranges": "bytes",
    "Content-Length": len,
  });
  fs.createReadStream(full, { start, end }).pipe(res);
});

await new Promise((r) => server.listen(0, "127.0.0.1", r));
const baseUrl = `http://127.0.0.1:${server.address().port}`;

try {
  const geo = await Texspace.open(baseUrl);

  // A signed single-shard URL must not swallow relative sidecar paths.
  const shard = await Texspace.openShard(baseUrl + "/shards/us_ca.txg?version=1");
  try {
    assert.equal((await shard.prefetch()).shard_id, "us_ca");
    const tz = await shard.timezone(37.7749, -122.4194, { tzPath: "../tz.txg" });
    assert.equal(tz.tzid, "America/Los_Angeles");
  } finally {
    shard.free();
  }

  // Verify prefetch API warms router.txg + enclosing regional shard (`us_ca`).
  const pf = await geo.prefetch(37.7749, -122.4194);
  assert.equal(pf.router_loaded, true);
  assert.equal(pf.shard_id, "us_ca");
  assert.ok(pf.macro_admins_loaded > 0);
  console.log("  [OK] Prefetch   :", pf.shard_id, `(${pf.elapsed_ms} ms, ${pf.range_stats.rtt_rounds} RTTs, ${pf.macro_admins_loaded} macro admins)`);

  // Verify MapLibre control class constructs cleanly in non-DOM environments.
  const ctrl = new TexspaceControl(geo, { reverseOnClick: true });
  assert.equal(typeof ctrl.onAdd, "function");
  assert.equal(typeof ctrl.onRemove, "function");

  // Test across 6 continents against the full 128-shard / 529.8M-rooftop planet!
  const ver = await geo.verify("4865 Mission St Apt 4B 94112 Oakland");
  assert.equal(ver.verified, true);
  assert.equal(ver.status, "verified_parcel");
  assert.equal(ver.apn, "6272-015B");
  assert.equal(ver.components.locality, "San Francisco");
  console.log("  [OK] US verify  :", ver.label, `(${ver.elapsed_ms} ms, ${ver.range_stats.rtt_rounds} RTTs, ${(ver.range_stats.bytes_fetched/1024).toFixed(0)} KB)`);

  const uk = await geo.search("10 Downing Street, London, SW1A 2AA", { limit: 2 });
  assert.ok(uk.results[0].label.includes("London"));
  console.log("  [OK] UK search  :", uk.results[0].label, `(${uk.elapsed_ms} ms, ${uk.range_stats.rtt_rounds} RTTs)`);

  const de = await geo.search("Friedrichstraße 43, Berlin", { limit: 2 });
  assert.ok(de.results[0].label.includes("Berlin"));
  console.log("  [OK] DE search  :", de.results[0].label, `(${de.elapsed_ms} ms, ${de.range_stats.rtt_rounds} RTTs)`);

  const jp = await geo.reverse(35.6595, 139.7004, { limit: 2 });
  assert.ok(jp.results.length > 0);
  console.log("  [OK] JP reverse :", jp.results[0].label, `(${jp.elapsed_ms} ms, ${jp.range_stats.rtt_rounds} RTTs)`);

  const au = await geo.reverse(-33.8568, 151.2153, { limit: 2 });
  assert.ok(au.results.length > 0);
  console.log("  [OK] AU reverse :", au.results[0].label, `(${au.elapsed_ms} ms, ${au.range_stats.rtt_rounds} RTTs)`);

  const br = await geo.reverse(-23.5614, -46.6559, { limit: 2 });
  assert.ok(br.results.length > 0);
  console.log("  [OK] BR reverse :", br.results[0].label, `(${br.elapsed_ms} ms, ${br.range_stats.rtt_rounds} RTTs)`);

  const ac = await geo.autocomplete("4865 Miss", { focus: [37.72, -122.44], limit: 3 });
  assert.ok(ac.results[0].label.includes("San Francisco"));
  assert.ok(ac.results[0].highlights?.length > 0);
  console.log("  [OK] US autocmp :", ac.results[0].label, `(${ac.elapsed_ms} ms, ${ac.range_stats.rtt_rounds} RTTs)`);

  const acUnf = await geo.autocomplete("4865 Mission St San Fran", { limit: 3 });
  assert.ok(acUnf.results[0].label.includes("San Francisco"));
  console.log("  [OK] Unfocused  :", acUnf.results[0].label, `(${acUnf.elapsed_ms} ms, ${acUnf.range_stats.rtt_rounds} RTTs)`);

  const tw = await geo.search("114臺北市內湖區瑞光路192號10樓", { limit: 1 });
  assert.equal(tw.results[0].housenumber, "192");
  console.log("  [OK] TW CJK     :", tw.results[0].label, `(${tw.elapsed_ms} ms, ${tw.range_stats.rtt_rounds} RTTs)`);

  const tube = await geo.search("Hammersmith (H&C Line) Underground Station, London, UK", { limit: 1 });
  assert.ok(tube.results[0].label.toLowerCase().includes("hammersmith"));
  console.log("  [OK] UK Tube    :", tube.results[0].label, `(${tube.elapsed_ms} ms, ${tube.range_stats.rtt_rounds} RTTs)`);

  const hwy = await geo.search("11300 E US 290 HWY STE 250 MANOR, TX 78653", { limit: 1 });
  assert.ok(hwy.results[0].label.includes("Manor"));
  console.log("  [OK] TX Highway :", hwy.results[0].label, `(${hwy.elapsed_ms} ms, ${hwy.range_stats.rtt_rounds} RTTs)`);

  const revSf = await geo.reverse(37.7485, -122.5020, { limit: 2 });
  assert.equal(revSf.results[0].components.locality, "San Francisco");
  console.log("  [OK] SF border  :", revSf.results[0].label, `(${revSf.elapsed_ms} ms, ${revSf.range_stats.rtt_rounds} RTTs)`);

  // TXG v4 precomputed admin + cross-border arterial + focus regression tests
  const paFocused = await geo.search("2750 middlefield rd", { focus: [37.4419, -122.1430], limit: 2 });
  assert.ok(paFocused.results[0].label.includes("Palo Alto"));
  console.log("  [OK] PA focused :", paFocused.results[0].label, `(${paFocused.elapsed_ms} ms, ${paFocused.range_stats.rtt_rounds} RTTs)`);

  const paUnf = await geo.search("2750 middlefield rd palo alto", { limit: 2 });
  assert.ok(paUnf.results[0].label.includes("Palo Alto"));
  console.log("  [OK] PA unfocus :", paUnf.results[0].label, `(${paUnf.elapsed_ms} ms, ${paUnf.range_stats.rtt_rounds} RTTs)`);

  const daly = await geo.search("6500 Mission St Daly City", { limit: 2 });
  assert.equal(daly.results[0].components.locality, "Daly City");
  console.log("  [OK] Daly City  :", daly.results[0].label, `(${daly.elapsed_ms} ms, ${daly.range_stats.rtt_rounds} RTTs)`);

  // #1 Fuzzy typo tolerance across addresses & global places (0 server, bounded Damerau-Levenshtein)
  const fuzzyCases = [
    ["4865 Mision St, San Francisco, CA 94112", (r) => r.apn === "6272-015B"],
    ["10 Dwoning Street, London", (r) => r.label.includes("10 Downing Street") && r.label.includes("London")],
    ["Califronia", (r) => r.name === "California"],
    ["San Fransisco", (r) => r.name === "San Francisco" && r.shard_id === "us_ca"],
    ["Philidelphia", (r) => r.name === "Philadelphia"],
    ["Lnodon", (r) => r.name === "London"],
  ];
  for (const [q, check] of fuzzyCases) {
    const res = await geo.search(q, { limit: 2 });
    assert.ok(res.results.length > 0 && check(res.results[0]), `Fuzzy typo failed for "${q}": got ${JSON.stringify(res.results[0])}`);
  }
  console.log(`  [OK] Fuzzy typos: ${fuzzyCases.length}/${fuzzyCases.length} passed (4865 Mision St, 10 Dwoning St, Califronia, San Fransisco, Philidelphia, Lnodon)`);

  // #2 Universal Serverless Spatial Joins (`TXGL` point-in-polygon + parallel `enrich`)
  if (hasCli) {
    const layerUrl = `${baseUrl}/_tmp/zones.txg`;
    const pipIn = await geo.lookupLayer(layerUrl, 37.72047, -122.43765);
    assert.equal(pipIn.layer, "sf_delivery");
    assert.equal(pipIn.count, 1);
    assert.equal(pipIn.matches[0].id, "SF-DELIVERY-A");
    assert.equal(pipIn.matches[0].properties.sla_mins, 20);
    // Point inside the polygon hole must NOT match
    const pipHole = await geo.lookupLayer(layerUrl, 37.708, -122.425);
    assert.equal(pipHole.count, 0);

    const enriched = await geo.enrich(37.72047, -122.43765, {
      reverse: true,
      timezone: true,
      spatial: true,
      layers: [layerUrl],
    });
    assert.ok(enriched.reverse?.label.includes("San Francisco"));
    assert.equal(enriched.timezone?.tzid, "America/Los_Angeles");
    assert.ok(enriched.spatial?.h3_r9);
    assert.equal(enriched.layers?.sf_delivery?.[0]?.id, "SF-DELIVERY-A");
    console.log("  [OK] TXGL+Enrich:", `${enriched.timezone.tzid} + layer=${enriched.layers.sf_delivery[0].id} (${enriched.elapsed_ms} ms, ${enriched.range_stats.rtt_rounds} RTTs)`);
  }

  // #3 Serverless Private Overlays (`mountGeoJSON` + static `TXGO`) + Relational `nearby()`
  const mountedCount = geo.mountGeoJSON("acme_mem", {
    type: "FeatureCollection",
    features: [
      {
        type: "Feature",
        id: "WH-MEM-1",
        properties: {
          name: "Acme Mission Fulfillment Center",
          category: "warehouse",
          address: "4850 Mission St, San Francisco, CA",
          dock_doors: 12,
        },
        geometry: { type: "Point", coordinates: [-122.4371, 37.7209] },
      },
    ],
  });
  assert.equal(mountedCount, 1);

  const ovHit = await geo.search("Acme Mission Fulfillment Center", { limit: 2 });
  assert.equal(ovHit.results[0].shard_id, "overlay:acme_mem");
  assert.equal(ovHit.results[0].properties?.dock_doors, 12);

  const relOverlay = await geo.nearby("warehouses within 2km of 4865 Mission St, San Francisco, CA 94112", {
    limit: 5,
  });
  assert.ok(relOverlay.results.some((r) => r.name === "Acme Mission Fulfillment Center" && r.distance_m < 120));
  assert.equal(geo.unmountOverlay("acme_mem"), true);

  if (hasCli) {
    geo.addOverlay(`${baseUrl}/_tmp/acme_sites.txg`);
    const staticOv = await geo.search("Acme Palo Alto Superhub", { limit: 2 });
    assert.equal(staticOv.results[0].shard_id, "overlay:acme_static");
    assert.equal(staticOv.results[0].properties?.chargers, "16");
    const nearStatic = await geo.nearby({
      lat: 37.4342,
      lon: -122.1325,
      radius_m: 500,
      category: "charger",
      includePlanet: false,
    });
    assert.equal(nearStatic.results[0].name, "Acme Palo Alto Superhub");
    geo.clearOverlays();
  }

  const relPlanet = await geo.nearby("stations within 2km of 10 Downing Street, London", { limit: 5 });
  assert.ok(relPlanet.anchor_label?.includes("10 Downing Street"));
  assert.ok(relPlanet.results.some((r) => /westminster.*station/i.test(r.name)));
  assert.ok(!relPlanet.results.some((r) => r.name.toLowerCase().includes("training")));
  console.log("  [OK] Overlays+Nb:", `${relPlanet.results[0].name} (${relPlanet.results[0].distance_m}m @ ${relPlanet.results[0].bearing_deg}°, ${relPlanet.elapsed_ms} ms)`);

  // Verify non-blocking background `warm()` populates transport cache so subsequent search makes 0 HTTP requests
  const warmRes = await geo.warm(["H3B 2Y5", { type: "timezone", lat: 37.7749, lon: -122.4194 }], {
    delayMs: 0,
    respectSaveData: false,
  });
  assert.equal(warmRes.warmed, 2);
  const reqsBeforeWarmHit = totalReqs;
  const warmedQc = await geo.search("H3B 2Y5", { limit: 1 });
  assert.ok(warmedQc.results[0].label.includes("H3B2Y5"));
  assert.equal(totalReqs, reqsBeforeWarmHit, "warmed query should be served with 0 extra HTTP requests");
  // Repeat warm call deduplicates already-warmed items
  const warmDup = await geo.warm(["H3B 2Y5"], { delayMs: 0, respectSaveData: false });
  assert.equal(warmDup.warmed, 0);
  assert.equal(warmDup.skipped, 1);
  // Aborted signal skips cleanly
  const acAbort = new AbortController();
  acAbort.abort();
  const warmAborted = await geo.warm(["California"], { signal: acAbort.signal, respectSaveData: false });
  assert.equal(warmAborted.warmed, 0);
  assert.equal(warmAborted.skipped, 1);
  console.log("  [OK] Warm API   :", warmedQc.results[0].label, `(${warmedQc.elapsed_ms} ms, 0 extra HTTP reqs after warm)`);

  // Verify `<texspace-address-input>` Web Component SSR safety + structured checkout autofill extraction
  assert.equal(typeof TexspaceAddressInputElement, "function");
  assert.equal(defineTexspaceAddressInput(), false); // No DOM in Node -> SSR safe
  const sfSearch = await geo.search("4865 Mission St Apt 4B, San Francisco, CA 94112", { limit: 1 });
  const detail = extractAddressDetail(sfSearch.results[0], ver);
  assert.equal(detail.addressLine1, "4865 Mission Street");
  assert.equal(detail.addressLine2, "Apt 4B");
  assert.equal(detail.city, "San Francisco");
  assert.equal(detail.region, "California");
  assert.equal(detail.postcode, "94112");
  assert.equal(detail.country, "United States");
  assert.equal(detail.countryCode, "US");
  assert.equal(detail.apn, "6272-015B");
  assert.equal(detail.deliverable, true);
  assert.equal(detail.verified, true);
  // Verify autofillFormFields populates mock form controls and emits input + change events
  const mockFields = [
    { attr: { autocomplete: "shipping address-level2" }, value: "", events: [] },
    { attr: { autocomplete: "postal-code" }, value: "", events: [] },
    { attr: { "data-texspace": "address-line2" }, value: "", events: [] },
    { attr: { "data-texspace": "apn" }, value: "", events: [] },
  ].map((f) => ({
    tagName: "INPUT",
    disabled: false,
    readOnly: false,
    value: "",
    events: f.events,
    getAttribute: (k) => f.attr[k] || null,
    dispatchEvent: (ev) => f.events.push(ev.type),
  }));
  const filledCount = autofillFormFields({ querySelectorAll: () => mockFields }, detail);
  assert.equal(filledCount, 4);
  assert.equal(mockFields[0].value, "San Francisco");
  assert.equal(mockFields[1].value, "94112");
  assert.equal(mockFields[2].value, "Apt 4B");
  assert.equal(mockFields[3].value, "6272-015B");
  assert.deepEqual(mockFields[0].events, ["input", "change"]);
  const mockGeoip = await resolveGeoipFocus("https://api.texspace.dev/v1/geoip", async () => ({
    ok: true,
    json: async () => ({
      found: true,
      lat: 37.4419,
      lon: -122.143,
      city: "Palo Alto",
      region: "California",
      country_code: "US",
    }),
  }));
  assert.equal(mockGeoip?.city, "Palo Alto");
  assert.equal(mockGeoip?.lat, 37.4419);
  const missGeoip = await resolveGeoipFocus("https://api.texspace.dev/v1/geoip", async () => ({
    ok: true,
    json: async () => ({ found: false }),
  }));
  assert.equal(missGeoip, null);
  console.log("  [OK] Element API:", `${detail.addressLine1} ${detail.addressLine2}, ${detail.city} ${detail.postcode} (deliverable=${detail.deliverable}, filled=${filledCount}, geoip=${mockGeoip.city})`);

  console.log(`  Cache stats: ${JSON.stringify(geo.cacheStats())} | HTTP 206 total: ${totalReqs} reqs, ${(totalBytes/1024).toFixed(0)} KB`);
  geo.free();

  // Also test offline `.txw.zst` city pack API if present
  if (fs.existsSync(sfPack)) {
    const sf = await TexspaceOffline.fromZstdBytes(new Uint8Array(fs.readFileSync(sfPack)));
    const s = sf.search("Golden Gate Bridge", 2);
    assert.ok(s.results[0].label.includes("Golden Gate"));
    console.log("  [OK] Offline TXW:", s.results[0].label);
    sf.free();
  }

  console.log("ALL JS SDK TESTS PASSED!");
} finally {
  server.close();
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
