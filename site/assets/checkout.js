/**
 * texspace.dev/checkout — Live interactive checkout-autofill playground powered by the real
 * `<texspace-address-input>` Web Component (`texspace/element`).
 */

import "../sdk/element.js?v=32";

const addrEl = document.getElementById("addr-el");
const form = document.getElementById("checkout-form");
const samplesEl = document.getElementById("ck-samples");
const telemetryEl = document.getElementById("ck-telemetry");
const btnReset = document.getElementById("btn-reset");
const verifyBox = document.getElementById("verify-box");
const vBadge = document.getElementById("v-badge");
const vStats = document.getElementById("v-stats");
const vMeta = document.getElementById("v-meta");
const vLines = document.getElementById("v-lines");
const codePayload = document.getElementById("code-payload");

const FIELD_IDS = ["f-unit", "f-city", "f-region", "f-zip", "f-country"];

function flashFilledFields() {
  for (const id of FIELD_IDS) {
    const el = document.getElementById(id);
    if (!el || !el.value) continue;
    el.classList.remove("flash");
    void el.offsetWidth;
    el.classList.add("flash");
    setTimeout(() => el.classList.remove("flash"), 1100);
  }
}

function renderVerification(detail) {
  if (!detail) {
    verifyBox.className = "verify-box";
    vBadge.className = "v-badge idle mono";
    vBadge.textContent = "Waiting for address selection";
    vStats.textContent = "0 API calls · 0 PII uploaded";
    vMeta.textContent = "Type an address or click a sample pill above to test instant autofill & deliverability verification.";
    vLines.style.display = "none";
    codePayload.textContent = "// Select an address in the form on the left to inspect `event.detail`...";
    return;
  }

  const ok = Boolean(detail.deliverable);
  verifyBox.className = `verify-box ${ok ? "ok" : "warn"}`;
  vBadge.className = `v-badge ${ok ? "ok" : "warn"} mono`;
  vBadge.textContent = ok
    ? `✓ Deliverable · ${detail.status}`
    : `⚠ Incomplete · ${detail.status} (needs street number)`;

  const rs = detail.rangeStats;
  if (rs) {
    const kb = (rs.bytes_fetched / 1024).toFixed(0);
    const ms = rs.elapsed_ms != null ? `${Math.round(rs.elapsed_ms)} ms` : "";
    vStats.textContent = `HTTP 206 · ${rs.rtt_rounds} RTTs · ${kb} KB · ${ms} · 0 PII uploaded`;
  } else {
    vStats.textContent = "0 API calls · 0 PII uploaded";
  }

  const metaParts = [];
  if (typeof detail.lat === "number" && typeof detail.lon === "number") {
    metaParts.push(`<span>Coords: <strong>${detail.lat.toFixed(5)}, ${detail.lon.toFixed(5)}</strong></span>`);
  }
  metaParts.push(`<span>Confidence: <strong>${Math.round((detail.confidence || 0) * 100)}%</strong></span>`);
  if (detail.apn) {
    metaParts.push(`<span>Parcel APN: <strong>${detail.apn}</strong></span>`);
  }
  if (detail.corrections?.length) {
    metaParts.push(`<span>Corrections: <strong>${detail.corrections.join(", ")}</strong></span>`);
  }
  if (detail.conflictingTokens?.length) {
    metaParts.push(`<span style="color:var(--accent-amber);">Rescued conflict: <strong>${detail.conflictingTokens.join(", ")}</strong></span>`);
  }
  vMeta.innerHTML = metaParts.join("");

  if (detail.formattedLines?.length) {
    vLines.style.display = "block";
    vLines.textContent = detail.formattedLines.join("\n");
  } else {
    vLines.style.display = "none";
  }

  const displayPayload = {
    addressLine1: detail.addressLine1,
    addressLine2: detail.addressLine2,
    city: detail.city,
    region: detail.region,
    postcode: detail.postcode,
    country: detail.country,
    lat: detail.lat,
    lon: detail.lon,
    apn: detail.apn || undefined,
    deliverable: detail.deliverable,
    status: detail.status,
    confidence: detail.confidence,
    corrections: detail.corrections,
    conflictingTokens: detail.conflictingTokens,
    formattedLines: detail.formattedLines,
  };
  codePayload.textContent = JSON.stringify(displayPayload, null, 2);
}

function renderGeoipStatus(loc) {
  if (!telemetryEl || !loc) return;
  const place = [loc.city, loc.region || loc.countryCode].filter(Boolean).join(", ");
  telemetryEl.textContent = place
    ? `GeoIP focus: ${place} (local shard pre-warmed) · HTTP 206 Range`
    : `GeoIP focus: ${loc.lat.toFixed(2)}, ${loc.lon.toFixed(2)} · HTTP 206 Range`;
}

function syncElementTheme() {
  const t = document.documentElement.getAttribute("data-theme");
  if (addrEl && (t === "light" || t === "dark")) {
    addrEl.theme = t;
  }
}
syncElementTheme();
window.addEventListener("texspace:themechange", syncElementTheme);

addrEl.addEventListener("texspace:geoip", (ev) => renderGeoipStatus(ev.detail));
if (addrEl.geoipLocation) renderGeoipStatus(addrEl.geoipLocation);

addrEl.addEventListener("texspace:select", (ev) => {
  flashFilledFields();
  renderVerification(ev.detail);
});

addrEl.addEventListener("texspace:clear", () => {
  renderVerification(null);
});

btnReset.addEventListener("click", () => {
  form.reset();
  addrEl.clear(false);
  samplesEl.querySelectorAll(".sample-btn").forEach((b) => b.classList.remove("active"));
  renderVerification(null);
});

// Sample buttons: instant click + hover/focus pre-warming + idle background warming
const sampleBtns = Array.from(samplesEl.querySelectorAll(".sample-btn"));

samplesEl.addEventListener("click", async (ev) => {
  const btn = ev.target.closest(".sample-btn");
  if (!btn) return;
  const q = btn.dataset.q;
  if (!q) return;
  sampleBtns.forEach((b) => b.classList.toggle("active", b === btn));
  // Clear prior fields so autofill changes are immediately visible
  for (const id of FIELD_IDS) {
    const el = document.getElementById(id);
    if (el) el.value = "";
  }
  await addrEl.query(q, { selectFirst: true });
});

const warmBtn = (btn) => {
  const q = btn?.dataset?.q;
  if (!q) return;
  addrEl.warm([q, { type: "verify", query: q }], { respectSaveData: false, delayMs: 0 }).catch(() => {});
};
samplesEl.addEventListener("pointerenter", (e) => warmBtn(e.target.closest(".sample-btn")), true);
samplesEl.addEventListener("focusin", (e) => warmBtn(e.target.closest(".sample-btn")));

// Background idle warming of all 5 fast checkout examples (search + verify, respects Save-Data)
const startIdleWarm = () => {
  const items = sampleBtns
    .map((b) => b.dataset.q)
    .filter(Boolean)
    .flatMap((q) => [q, { type: "verify", query: q }]);
  addrEl.warm(items, { respectSaveData: true, delayMs: 80 }).catch(() => {});
};
if (typeof window.requestIdleCallback === "function") {
  window.requestIdleCallback(startIdleWarm, { timeout: 1400 });
} else {
  setTimeout(startIdleWarm, 400);
}

// Code snippet tabs & copy buttons
document.querySelectorAll(".snip-tab").forEach((tab) => {
  tab.addEventListener("click", () => {
    const key = tab.dataset.snip;
    document.querySelectorAll(".snip-tab").forEach((t) => t.classList.toggle("active", t === tab));
    document.querySelectorAll(".snip-pane").forEach((p) => p.classList.toggle("active", p.id === `snip-${key}`));
  });
});

document.querySelectorAll(".snip-copy").forEach((btn) => {
  btn.addEventListener("click", async () => {
    const target = document.getElementById(btn.dataset.copyTarget);
    if (!target) return;
    try {
      await navigator.clipboard.writeText(target.textContent || "");
      const orig = btn.textContent;
      btn.textContent = "Copied";
      setTimeout(() => { btn.textContent = orig; }, 1300);
    } catch (_) {}
  });
});

// Interactive monthly checkout cost calculator (2026 published public pay-as-you-go tiers)
const VOLUMES = [5_000, 25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000];
const GOOGLE_PRO_TIERS = [
  { upTo: 5_000, rate: 0 },
  { upTo: 100_000, rate: 17.0 },
  { upTo: 500_000, rate: 13.6 },
  { upTo: 1_000_000, rate: 10.2 },
  { upTo: Infinity, rate: 5.1 },
];
const MAPBOX_AUTOFILL_TIERS = [
  { upTo: 1_000, rate: 0 },
  { upTo: 100_000, rate: 12.5 },
  { upTo: 500_000, rate: 10.0 },
  { upTo: 1_000_000, rate: 8.75 },
  { upTo: Infinity, rate: 7.5 },
];
function tieredCost(units, tiers) {
  let rem = units, prev = 0, total = 0;
  for (const { upTo, rate } of tiers) {
    if (rem <= 0) break;
    const cap = upTo === Infinity ? rem : Math.max(0, upTo - prev);
    const slice = Math.min(rem, cap);
    total += (slice / 1000) * rate;
    rem -= slice;
    prev = upTo;
  }
  return Math.round(total);
}
const slider = document.getElementById("calc-slider");
const volEl = document.getElementById("calc-vol");
const googleEl = document.getElementById("p-google");
const mapboxEl = document.getElementById("p-mapbox");

function updateCalc() {
  const v = VOLUMES[Number(slider.value)] || 100_000;
  volEl.textContent = `${v.toLocaleString()} checkouts / mo`;
  const gCost = tieredCost(v, GOOGLE_PRO_TIERS);
  const mCost = tieredCost(v, MAPBOX_AUTOFILL_TIERS);
  googleEl.textContent = `$${gCost.toLocaleString()} / mo`;
  mapboxEl.textContent = `$${mCost.toLocaleString()} / mo`;
}
slider.addEventListener("input", updateCalc);
updateCalc();
