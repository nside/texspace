/**
 * texspace.dev/pricing — Interactive Anti-Pricing & Geocoding/Autocomplete Bill Calculator.
 *
 * Models published 2026 pay-as-you-go public list tiers (without custom enterprise contracts)
 * across Google Maps Platform (Places API New + Geocoding + Address Validation), Mapbox
 * (Address Autofill / Search Box + Permanent/Temporary Geocoding), HERE (Autosuggest + Geocode),
 * ArcGIS Location Platform (Suggest + Stored/Ephemeral Geocode), Smarty, Loqate, and texspace
 * (Static R2 + CDN vs. Self-Hosted NVMe VPS).
 */

const SESSION_STEPS = [
  0, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000,
  1_000_000, 2_500_000, 5_000_000, 10_000_000,
];

const GEOCODE_STEPS = [
  0, 10_000, 50_000, 100_000, 250_000, 500_000,
  1_000_000, 2_000_000, 5_000_000, 10_000_000,
];

const PRESETS = {
  checkout: {
    sessionsIdx: 5,   // 100k
    geocodesIdx: 2,   // 50k
    abandonPct: 35,
    callsPerSession: 4,
    permanentStorage: true,
    validation: false,
    googleMode: "pro",
  },
  scaleup: {
    sessionsIdx: 8,   // 1M
    geocodesIdx: 5,   // 500k
    abandonPct: 35,
    callsPerSession: 4,
    permanentStorage: true,
    validation: true,
    googleMode: "pro",
  },
  consumer: {
    sessionsIdx: 11,  // 10M
    geocodesIdx: 7,   // 2M
    abandonPct: 40,
    callsPerSession: 4,
    permanentStorage: true,
    validation: false,
    googleMode: "pro",
  },
  batch: {
    sessionsIdx: 0,   // 0
    geocodesIdx: 8,   // 5M
    abandonPct: 0,
    callsPerSession: 4,
    permanentStorage: true,
    validation: false,
    googleMode: "pro",
  },
  trap: {
    sessionsIdx: 5,   // 100k
    geocodesIdx: 0,   // 0
    abandonPct: 35,
    callsPerSession: 8,
    permanentStorage: true,
    validation: false,
    googleMode: "essentials",
  },
};

// Published 2026 piecewise public pricing tiers (USD per 1,000 events)
const GOOGLE_GEOCODING_TIERS = [
  { upTo: 10_000, rate: 0 },
  { upTo: 100_000, rate: 5.0 },
  { upTo: 500_000, rate: 4.0 },
  { upTo: 1_000_000, rate: 3.0 },
  { upTo: 5_000_000, rate: 1.5 },
  { upTo: Infinity, rate: 0.38 },
];

const GOOGLE_AC_REQ_TIERS = [
  { upTo: 10_000, rate: 0 },
  { upTo: 100_000, rate: 2.83 },
  { upTo: 500_000, rate: 2.27 },
  { upTo: 1_000_000, rate: 1.7 },
  { upTo: 5_000_000, rate: 0.85 },
  { upTo: Infinity, rate: 0.21 },
];

const GOOGLE_DETAILS_ESSENTIALS_TIERS = GOOGLE_GEOCODING_TIERS;

const GOOGLE_DETAILS_PRO_TIERS = [
  { upTo: 5_000, rate: 0 },
  { upTo: 100_000, rate: 17.0 },
  { upTo: 500_000, rate: 13.6 },
  { upTo: 1_000_000, rate: 10.2 },
  { upTo: 5_000_000, rate: 5.1 },
  { upTo: Infinity, rate: 1.28 },
];

const GOOGLE_VALIDATION_ENT_TIERS = [
  { upTo: 1_000, rate: 0 },
  { upTo: 100_000, rate: 25.0 },
  { upTo: 500_000, rate: 20.0 },
  { upTo: 1_000_000, rate: 15.0 },
  { upTo: 5_000_000, rate: 7.5 },
  { upTo: Infinity, rate: 1.88 },
];

const MAPBOX_AUTOFILL_TIERS = [
  { upTo: 1_000, rate: 0 },
  { upTo: 100_000, rate: 12.5 },
  { upTo: 500_000, rate: 10.0 },
  { upTo: 1_000_000, rate: 8.75 },
  { upTo: Infinity, rate: 7.5 },
];

const MAPBOX_TEMP_GEOCODE_TIERS = [
  { upTo: 100_000, rate: 0 },
  { upTo: 500_000, rate: 0.75 },
  { upTo: 1_000_000, rate: 0.6 },
  { upTo: Infinity, rate: 0.45 },
];

const MAPBOX_PERM_GEOCODE_TIERS = [
  { upTo: Infinity, rate: 5.0 },
];

const HERE_AUTOSUGGEST_TIERS = [
  { upTo: 5_000, rate: 0 },
  { upTo: Infinity, rate: 2.0 },
];

const HERE_GEOCODE_TIERS = [
  { upTo: 30_000, rate: 0 },
  { upTo: Infinity, rate: 0.83 },
];

const ARCGIS_EPHEMERAL_TIERS = [
  { upTo: 20_000, rate: 0 },
  { upTo: Infinity, rate: 0.5 },
];

const ARCGIS_STORED_TIERS = [
  { upTo: Infinity, rate: 4.0 },
];

function tieredCost(units, tiers) {
  let rem = Math.max(0, units);
  let prev = 0;
  let total = 0;
  for (const { upTo, rate } of tiers) {
    if (rem <= 0) break;
    const cap = upTo === Infinity ? rem : Math.max(0, upTo - prev);
    const slice = Math.min(rem, cap);
    total += (slice / 1000) * rate;
    rem -= slice;
    prev = upTo;
  }
  return total;
}

function fmtUsd(n) {
  if (n === 0) return "$0";
  if (n < 10) return `$${n.toFixed(2)}`;
  return `$${Math.round(n).toLocaleString("en-US")}`;
}

function fmtCount(n) {
  if (n >= 1_000_000) {
    const m = n / 1_000_000;
    return `${Number.isInteger(m) ? m : m.toFixed(1)}M`;
  }
  if (n >= 1_000) {
    const k = n / 1_000;
    return `${Number.isInteger(k) ? k : k.toFixed(1)}k`;
  }
  return String(n);
}

function computeAll(state) {
  const {
    sessions,
    geocodes,
    abandonPct,
    callsPerSession,
    permanentStorage,
    validation,
    googleMode,
  } = state;

  const abandonFrac = Math.min(0.85, Math.max(0, abandonPct / 100));
  const completed = Math.round(sessions * (1 - abandonFrac));
  const abandoned = Math.max(0, sessions - completed);
  const totalCalls = sessions * callsPerSession;

  // 1. texspace — Static .txg v4 on Cloudflare R2 + CDN (focused GeoIP sessions)
  // Focused debounced session ~60 range reads, forward geocode ~6 range reads; ~85% CDN hit rate
  const rawRangeReads = sessions * 60 + geocodes * 6;
  const originReads = rawRangeReads * 0.15;
  const r2ClassB = Math.max(0, originReads - 10_000_000) / 1_000_000 * 0.36;
  const texStaticMonthly = sessions === 0 && geocodes === 0 ? 0.27 : 0.27 + r2ClassB;
  const texStaticNote =
    r2ClassB <= 0.01
      ? `18 GB R2 storage ($0.27) + ${fmtCount(Math.round(originReads))} origin reads (inside 10M free Class B ops at 85% CDN hit, $0 egress)`
      : `18 GB R2 storage ($0.27) + ${fmtCount(Math.round(originReads))} origin Class B reads at 85% CDN hit ($0 egress)`;

  // 2. texspace — Self-hosted `texspace serve` on NVMe VPS
  const combinedLoad = totalCalls + geocodes;
  let texVpsMonthly = 15;
  let texVpsSpec = "1 NVMe VPS (4–8 GB RAM), $0/req";
  if (combinedLoad > 20_000_000) {
    texVpsMonthly = 60;
    texVpsSpec = "2× HA NVMe VPS (16 GB RAM), $0/req";
  } else if (combinedLoad > 2_000_000) {
    texVpsMonthly = 30;
    texVpsSpec = "1 NVMe VPS (16 GB RAM), $0/req";
  }

  // 3. Google Maps Platform (Places API New + Geocoding + Address Validation)
  const gAbandonedReqs = abandoned * callsPerSession;
  let gCompletedAcReqs = 0;
  let gTerminateCost = 0;
  let gTermLabel = "";

  if (completed > 0) {
    if (validation) {
      gTerminateCost = tieredCost(completed, GOOGLE_VALIDATION_ENT_TIERS);
      gTermLabel = `${fmtCount(completed)} Validation Ent. ($25→$1.88/1k)`;
    } else if (googleMode === "essentials") {
      // Official Places API (New) rule: terminating with Place Details Essentials bills the first 12 AC requests individually!
      gCompletedAcReqs = completed * Math.min(12, callsPerSession);
      gTerminateCost = tieredCost(completed, GOOGLE_DETAILS_ESSENTIALS_TIERS);
      gTermLabel = `${fmtCount(completed)} Details Essentials ($5→$0.38/1k) + ${fmtCount(gCompletedAcReqs)} billed AC reqs (12-req trap!)`;
    } else {
      gTerminateCost = tieredCost(completed, GOOGLE_DETAILS_PRO_TIERS);
      gTermLabel = `${fmtCount(completed)} Details Pro ($17→$1.28/1k)`;
    }
  }
  const gAcCost = tieredCost(gAbandonedReqs + gCompletedAcReqs, GOOGLE_AC_REQ_TIERS);
  const gGeoCost = tieredCost(geocodes, GOOGLE_GEOCODING_TIERS);
  const googleMonthly = gTerminateCost + gAcCost + gGeoCost;

  const gParts = [];
  if (completed > 0) gParts.push(gTermLabel);
  if (gAbandonedReqs > 0) gParts.push(`${fmtCount(gAbandonedReqs)} abandoned keystrokes ($2.83→$0.21/1k)`);
  if (geocodes > 0) gParts.push(`${fmtCount(geocodes)} geocodes ($5→$0.38/1k)`);

  // 4. Mapbox (Address Autofill sessions + Permanent/Temporary Geocoding)
  const mbAutofill = tieredCost(sessions, MAPBOX_AUTOFILL_TIERS);
  const mbGeo = tieredCost(
    geocodes,
    permanentStorage ? MAPBOX_PERM_GEOCODE_TIERS : MAPBOX_TEMP_GEOCODE_TIERS
  );
  const mapboxMonthly = mbAutofill + mbGeo;
  const mbParts = [];
  if (sessions > 0) mbParts.push(`${fmtCount(sessions)} Autofill sessions ($12.50→$7.50/1k; abandoned billed)`);
  if (geocodes > 0) {
    mbParts.push(
      permanentStorage
        ? `${fmtCount(geocodes)} Permanent geocodes ($5.00/1k)`
        : `${fmtCount(geocodes)} Temporary geocodes ($0.75→$0.45/1k)`
    );
  }

  // 5. HERE (Autosuggest per keystroke + Geocoding v7)
  const hereAc = tieredCost(totalCalls, HERE_AUTOSUGGEST_TIERS);
  const hereGeo = tieredCost(geocodes, HERE_GEOCODE_TIERS);
  const hereMonthly = hereAc + hereGeo;
  const hereParts = [];
  if (totalCalls > 0) hereParts.push(`${fmtCount(totalCalls)} Autosuggest calls ($2.00/1k base)`);
  if (geocodes > 0) hereParts.push(`${fmtCount(geocodes)} Geocodes ($0.83/1k)`);

  // 6. ArcGIS Location Platform (/suggest free + stored/ephemeral geocode on selection)
  const arcEvents = completed + geocodes;
  const arcMonthly = tieredCost(
    arcEvents,
    permanentStorage ? ARCGIS_STORED_TIERS : ARCGIS_EPHEMERAL_TIERS
  );
  const arcNote = permanentStorage
    ? `/suggest $0 + ${fmtCount(arcEvents)} stored geocodes (forStorage=true @ $4.00/1k; 68.4% 12c AC accuracy)`
    : `/suggest $0 + ${fmtCount(arcEvents)} ephemeral geocodes ($0.50/1k after 20k free; 68.4% 12c AC accuracy)`;

  // 7. Loqate (Checkout Capture specialist — US/CA floor $43/1k completed checkout captures)
  const loqateMonthly = (completed / 1000) * 43;
  const loqateNote = `${fmtCount(completed)} US/CA checkout captures @ $43/1k floor (Intl runs $61–$108/1k)`;

  const rows = [
    {
      id: "texspace-r2",
      name: "texspace (Static R2 + CDN)",
      tag: "Serverless · 0 servers",
      monthly: texStaticMonthly,
      formula: texStaticNote,
      storage: "Allowed (MIT + OSMF)",
      storageClass: "ok",
      pii: "0 PII sent (in-browser WASM)",
      isTexspace: true,
    },
    {
      id: "texspace-vps",
      name: "texspace (Self-Hosted VPS)",
      tag: "19–36 ms p50 · Unfocused OK",
      monthly: texVpsMonthly,
      formula: `${texVpsSpec} · $0 keystroke, abandonment & validation fees`,
      storage: "Allowed (MIT + OSMF)",
      storageClass: "ok",
      pii: "0 3rd-party PII (your VPC)",
      isTexspace: true,
    },
    {
      id: "google",
      name: "Google Maps Platform",
      tag: validation ? "Validation Ent. + AC" : googleMode === "essentials" ? "Essentials 12-req trap!" : "Places Pro + Geocode",
      monthly: googleMonthly,
      formula: gParts.join(" + ") || "No billable traffic selected",
      storage: permanentStorage ? "Restricted (§3.2.3(a))" : "Ephemeral only",
      storageClass: permanentStorage ? "bad" : "warn",
      pii: "Every keystroke sent to Google",
    },
    {
      id: "mapbox",
      name: "Mapbox (Autofill + v6)",
      tag: permanentStorage ? "Autofill + Permanent" : "Autofill + Temporary",
      monthly: mapboxMonthly,
      formula: mbParts.join(" + ") || "No billable traffic selected",
      storage: permanentStorage ? "Permanent tier ($5/1k geo)" : "Temporary only",
      storageClass: "warn",
      pii: "Every keystroke sent to Mapbox",
    },
    {
      id: "here",
      name: "HERE (Autosuggest + v7)",
      tag: "Per-keystroke base plan",
      monthly: hereMonthly,
      formula: hereParts.join(" + ") || "No billable traffic selected",
      storage: permanentStorage ? "Enterprise contract req." : "Ephemeral only",
      storageClass: permanentStorage ? "bad" : "warn",
      pii: "Every keystroke sent to HERE",
    },
    {
      id: "arcgis",
      name: "ArcGIS Location Platform",
      tag: permanentStorage ? "forStorage=true (8×)" : "Not stored ($0.50/1k)",
      monthly: arcMonthly,
      formula: arcNote,
      storage: permanentStorage ? "Allowed at $4/1k" : "No permanent DB storage",
      storageClass: permanentStorage ? "warn" : "warn",
      pii: "Sent to Esri servers",
    },
    ...(sessions > 0
      ? [
          {
            id: "loqate",
            name: "Loqate (Address Capture)",
            tag: "Checkout specialist",
            monthly: loqateMonthly,
            formula: loqateNote,
            storage: "Allowed (prepaid packs)",
            storageClass: "ok",
            pii: "Sent to Loqate servers",
          },
        ]
      : []),
  ];

  return { rows, completed, abandoned, totalCalls, googleMonthly, mapboxMonthly, texStaticMonthly, texVpsMonthly };
}

function initPricingCalculator() {
  const elSessions = document.getElementById("in-sessions");
  const elGeocodes = document.getElementById("in-geocodes");
  const elAbandon = document.getElementById("in-abandon");
  const elCalls = document.getElementById("in-calls");
  const elPermanent = document.getElementById("in-permanent");
  const elValidation = document.getElementById("in-validation");
  const elGoogleMode = document.getElementById("in-google-mode");

  if (!elSessions) return;

  const lblSessions = document.getElementById("lbl-sessions");
  const lblGeocodes = document.getElementById("lbl-geocodes");
  const lblAbandon = document.getElementById("lbl-abandon");
  const lblCalls = document.getElementById("lbl-calls");
  const elSummaryMeta = document.getElementById("calc-summary-meta");
  const elSavingsBig = document.getElementById("calc-savings-big");
  const elSavingsSub = document.getElementById("calc-savings-sub");
  const elResults = document.getElementById("calc-results");
  const presetBtns = Array.from(document.querySelectorAll("[data-preset]"));

  function readState() {
    return {
      sessions: SESSION_STEPS[Number(elSessions.value)] ?? 100_000,
      geocodes: GEOCODE_STEPS[Number(elGeocodes.value)] ?? 50_000,
      abandonPct: Number(elAbandon.value) || 0,
      callsPerSession: Number(elCalls.value) || 4,
      permanentStorage: Boolean(elPermanent.checked),
      validation: Boolean(elValidation.checked),
      googleMode: elGoogleMode.value || "pro",
    };
  }

  function applyPreset(key) {
    const p = PRESETS[key];
    if (!p) return;
    elSessions.value = String(p.sessionsIdx);
    elGeocodes.value = String(p.geocodesIdx);
    elAbandon.value = String(p.abandonPct);
    elCalls.value = String(p.callsPerSession);
    elPermanent.checked = p.permanentStorage;
    elValidation.checked = p.validation;
    elGoogleMode.value = p.googleMode;
    presetBtns.forEach((b) => b.classList.toggle("active", b.dataset.preset === key));
    render();
  }

  function render() {
    const state = readState();
    lblSessions.textContent = `${state.sessions.toLocaleString("en-US")} / mo`;
    lblGeocodes.textContent = `${state.geocodes.toLocaleString("en-US")} / mo`;
    lblAbandon.textContent = `${state.abandonPct}%`;
    lblCalls.textContent = `${state.callsPerSession} calls`;

    const res = computeAll(state);
    const totalEvents = state.sessions + state.geocodes;
    elSummaryMeta.textContent =
      `${res.completed.toLocaleString("en-US")} completed · ` +
      `${res.abandoned.toLocaleString("en-US")} abandoned · ` +
      `${res.totalCalls.toLocaleString("en-US")} autocomplete calls/mo`;

    const vsGoogleYr = Math.max(0, (res.googleMonthly - res.texStaticMonthly) * 12);
    const vsMapboxYr = Math.max(0, (res.mapboxMonthly - res.texStaticMonthly) * 12);
    elSavingsBig.textContent = `${fmtUsd(vsGoogleYr)} / yr`;
    elSavingsSub.textContent =
      `saved vs. Google Maps (${fmtUsd(vsMapboxYr)}/yr vs. Mapbox) · ` +
      `texspace R2: ${fmtUsd(res.texStaticMonthly)}/mo · Self-hosted VPS: ${fmtUsd(res.texVpsMonthly)}/mo`;

    const coreMax = Math.max(
      100,
      ...res.rows.filter((r) => r.id !== "loqate").map((r) => r.monthly)
    );

    elResults.innerHTML = res.rows
      .map((r) => {
        const pct = r.monthly <= 0 ? 0 : Math.max(1.5, Math.min(100, (r.monthly / coreMax) * 100));
        const effPer1k = totalEvents > 0 ? (r.monthly / (totalEvents / 1000)) : 0;
        const effStr = totalEvents > 0
          ? (effPer1k < 0.01 ? `<$0.01/1k` : `$${effPer1k.toFixed(2)}/1k`)
          : "—";
        const annual = fmtUsd(r.monthly * 12);
        return `
          <div class="pr-row ${r.isTexspace ? "is-tex" : ""}">
            <div class="pr-row-top">
              <div class="pr-vendor-block">
                <div class="pr-vendor-line">
                  <strong class="pr-vendor">${r.name}</strong>
                  <span class="pr-tag mono">${r.tag}</span>
                </div>
                <div class="pr-formula">${r.formula}</div>
              </div>
              <div class="pr-price-block mono">
                <div class="pr-monthly">${fmtUsd(r.monthly)}<span>/mo</span></div>
                <div class="pr-annual">${annual}/yr &middot; ${effStr}</div>
              </div>
            </div>
            <div class="pr-bar-track" aria-hidden="true">
              <div class="pr-bar-fill ${r.isTexspace ? "tex" : ""}" style="width:${pct.toFixed(2)}%"></div>
            </div>
            <div class="pr-meta mono">
              <span class="pr-badge ${r.storageClass}">DB Storage: ${r.storage}</span>
              <span class="pr-pii">${r.pii}</span>
            </div>
          </div>
        `;
      })
      .join("");
  }

  for (const input of [elSessions, elGeocodes, elAbandon, elCalls, elPermanent, elValidation, elGoogleMode]) {
    input.addEventListener("input", () => {
      presetBtns.forEach((b) => b.classList.remove("active"));
      render();
    });
    input.addEventListener("change", () => {
      presetBtns.forEach((b) => b.classList.remove("active"));
      render();
    });
  }

  presetBtns.forEach((btn) => {
    btn.addEventListener("click", () => applyPreset(btn.dataset.preset));
  });

  applyPreset("checkout");
}

initPricingCalculator();
