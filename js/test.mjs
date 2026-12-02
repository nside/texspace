import assert from "node:assert/strict";
import fs from "node:fs";
import http from "node:http";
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

const planetDir = path.resolve("../data/txg_planet_v2");
const sfPack = path.resolve("../site/wasm/sf_city.txw.zst");

// 1. Start a dumb static-only HTTP server supporting ONLY `Range: bytes=start-end` (206 Partial Content).
let totalReqs = 0;
let totalBytes = 0;
const server = http.createServer((req, res) => {
  const rel = req.url.split("?")[0].replace(/^\/+/, "");
  const full = path.join(planetDir, rel);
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

  // Test across 6 continents against the full 128-shard / 427M-rooftop planet!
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

  // TXG v2 precomputed admin + cross-border arterial + focus regression tests
  const paFocused = await geo.search("2750 middlefield rd", { focus: [37.4419, -122.1430], limit: 2 });
  assert.ok(paFocused.results[0].label.includes("Palo Alto"));
  console.log("  [OK] PA focused :", paFocused.results[0].label, `(${paFocused.elapsed_ms} ms, ${paFocused.range_stats.rtt_rounds} RTTs)`);

  const paUnf = await geo.search("2750 middlefield rd palo alto", { limit: 2 });
  assert.ok(paUnf.results[0].label.includes("Palo Alto"));
  console.log("  [OK] PA unfocus :", paUnf.results[0].label, `(${paUnf.elapsed_ms} ms, ${paUnf.range_stats.rtt_rounds} RTTs)`);

  const daly = await geo.search("6500 Mission St Daly City", { limit: 2 });
  assert.equal(daly.results[0].components.locality, "Daly City");
  console.log("  [OK] Daly City  :", daly.results[0].label, `(${daly.elapsed_ms} ms, ${daly.range_stats.rtt_rounds} RTTs)`);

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
}
