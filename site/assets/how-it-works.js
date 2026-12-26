/**
 * texspace.dev/how-it-works — Interactive S2 Hilbert CellUnion Intersection Visualizer,
 * Cadastral/Rooftop Snapping SVG toggle, and Parse-First vs. TEXSPACE execution trace.
 */

function readThemePalette() {
  const cs = getComputedStyle(document.documentElement);
  const isLight = document.documentElement.getAttribute("data-theme") === "light";
  const get = (v, fb) => (cs.getPropertyValue(v) || "").trim() || fb;
  return {
    isLight,
    bg: get("--code-bg", isLight ? "#f8fafc" : "#080b11"),
    surface: get("--surface", isLight ? "#f1f5f9" : "#14181f"),
    cardBg: isLight ? "rgba(255, 255, 255, 0.94)" : "rgba(14, 22, 36, 0.92)",
    cardStroke: isLight ? "rgba(15, 23, 42, 0.14)" : "rgba(148, 163, 184, 0.20)",
    gridStroke: isLight ? "rgba(15, 23, 42, 0.11)" : "rgba(148, 163, 184, 0.13)",
    curveStroke: isLight ? "rgba(15, 23, 42, 0.18)" : "rgba(148, 163, 184, 0.22)",
    text: get("--text", isLight ? "#0f172a" : "#eef1f5"),
    muted: get("--fg-muted", isLight ? "#475569" : "#94a3b8"),
    blue: get("--accent-blue", isLight ? "#0284c7" : "#38bdf8"),
    green: get("--accent-green", isLight ? "#059669" : "#34d399"),
    amber: get("--accent-amber", isLight ? "#b45309" : "#fbbf24"),
    rose: get("--accent-rose", isLight ? "#e11d48" : "#fb7185"),
    violet: get("--tok-b", isLight ? "#6d28d9" : "#c4b5fd"),
  };
}

// ---------------------------------------------------------------------------
// Hilbert Curve Bijection: xy2d <-> d2xy on n x n grid (n = 2^order)
// ---------------------------------------------------------------------------
function rot(n, x, y, rx, ry) {
  if (ry === 0) {
    if (rx === 1) {
      x = n - 1 - x;
      y = n - 1 - y;
    }
    return [y, x];
  }
  return [x, y];
}

function xy2d(n, x, y) {
  let d = 0;
  let cx = x;
  let cy = y;
  for (let s = n >> 1; s > 0; s >>= 1) {
    const rx = (cx & s) > 0 ? 1 : 0;
    const ry = (cy & s) > 0 ? 1 : 0;
    d += s * s * ((3 * rx) ^ ry);
    [cx, cy] = rot(s, cx, cy, rx, ry);
  }
  return d;
}

function d2xy(n, d) {
  let x = 0;
  let y = 0;
  let t = d;
  for (let s = 1; s < n; s <<= 1) {
    const rx = 1 & (t >> 1);
    const ry = 1 & (t ^ rx);
    [x, y] = rot(s, x, y, rx, ry);
    x += s * rx;
    y += s * ry;
    t >>= 2;
  }
  return [x, y];
}

function toRanges(sortedIds) {
  if (!sortedIds.length) return [];
  const ranges = [];
  let start = sortedIds[0];
  let end = sortedIds[0];
  for (let i = 1; i < sortedIds.length; i++) {
    if (sortedIds[i] === end + 1) {
      end = sortedIds[i];
    } else {
      ranges.push([start, end]);
      start = sortedIds[i];
      end = sortedIds[i];
    }
  }
  ranges.push([start, end]);
  return ranges;
}

function intersectSorted(a, b) {
  const out = [];
  let i = 0;
  let j = 0;
  while (i < a.length && j < b.length) {
    if (a[i] === b[j]) {
      out.push(a[i]);
      i++;
      j++;
    } else if (a[i] < b[j]) {
      i++;
    } else {
      j++;
    }
  }
  return out;
}

function rasterizeBoxes(n, boxes) {
  const ds = [];
  for (let gx = 0; gx < n; gx++) {
    const cx0 = gx / n;
    const cx1 = (gx + 1) / n;
    for (let gy = 0; gy < n; gy++) {
      const cy0 = gy / n;
      const cy1 = (gy + 1) / n;
      for (const [x0, y0, x1, y1] of boxes) {
        if (cx0 < x1 && cx1 > x0 && cy0 < y1 && cy1 > y0) {
          ds.push(xy2d(n, gx, gy));
          break;
        }
      }
    }
  }
  ds.sort((a, b) => a - b);
  return ds;
}

function fakeS2Hex(basePrefix, order, d) {
  const shift = order === 2 ? 12 : order === 3 ? 8 : 4;
  const val = (d << shift) >>> 0;
  return `${basePrefix}${val.toString(16).padStart(4, "0")}`;
}

// ---------------------------------------------------------------------------
// 1. Interactive S2 CellUnion Intersection Visualizer (2D Grid + 1D Intervals)
// ---------------------------------------------------------------------------
const S2_SCENARIOS = {
  sf_conflict: {
    label: "4865 Mission St 94112 Sacramento",
    s2Prefix: "8085",
    regionNote: "San Francisco (left) · Central Valley / Sacramento (right)",
    tokens: [
      {
        id: "mission",
        label: 'street="mission st"',
        colorKey: "blue",
        defaultOn: true,
        boxes: [
          [0.16, 0.14, 0.36, 0.84],
          [0.74, 0.64, 0.90, 0.88],
        ],
      },
      {
        id: "zip94112",
        label: 'postal="94112"',
        colorKey: "amber",
        defaultOn: true,
        boxes: [[0.14, 0.54, 0.36, 0.73]],
      },
      {
        id: "sacramento",
        label: 'city="sacramento"',
        colorKey: "rose",
        defaultOn: true,
        boxes: [[0.62, 0.14, 0.92, 0.47]],
      },
      {
        id: "sf",
        label: 'city="san francisco"',
        colorKey: "violet",
        defaultOn: false,
        boxes: [[0.04, 0.08, 0.46, 0.88]],
      },
    ],
  },
  lincoln_swap: {
    label: "Washington St, Lincoln",
    s2Prefix: "8790",
    regionNote: "Lincoln, NE (left) · Lincoln, MA (right) · Disambiguate with state or viewport",
    tokens: [
      {
        id: "washington",
        label: 'street="washington st"',
        colorKey: "blue",
        defaultOn: true,
        boxes: [
          [0.14, 0.26, 0.34, 0.44],
          [0.66, 0.24, 0.86, 0.42],
          [0.42, 0.72, 0.58, 0.90],
        ],
      },
      {
        id: "lincoln",
        label: 'city="lincoln"',
        colorKey: "amber",
        defaultOn: true,
        boxes: [
          [0.06, 0.16, 0.40, 0.56],
          [0.58, 0.14, 0.92, 0.54],
        ],
      },
      {
        id: "nebraska",
        label: 'state="nebraska"',
        colorKey: "violet",
        defaultOn: false,
        boxes: [[0.02, 0.04, 0.46, 0.94]],
      },
      {
        id: "focus_ma",
        label: "viewport(Boston/MA)",
        colorKey: "rose",
        defaultOn: false,
        boxes: [[0.54, 0.04, 0.98, 0.62]],
      },
    ],
  },
  baker_london: {
    label: "221B Baker St NW1 London",
    s2Prefix: "4876",
    regionNote: "Greater London metro collapsing telescopically to Marylebone / NW1",
    tokens: [
      {
        id: "london",
        label: 'city="london"',
        colorKey: "violet",
        defaultOn: true,
        boxes: [[0.08, 0.10, 0.92, 0.90]],
      },
      {
        id: "nw1",
        label: 'postal="nw1"',
        colorKey: "amber",
        defaultOn: true,
        boxes: [[0.22, 0.16, 0.54, 0.50]],
      },
      {
        id: "baker",
        label: 'street="baker st"',
        colorKey: "blue",
        defaultOn: true,
        boxes: [[0.30, 0.22, 0.44, 0.72]],
      },
      {
        id: "fake",
        label: 'typo="atlantis"',
        colorKey: "rose",
        defaultOn: false,
        boxes: [],
      },
    ],
  },
};

function solveMaximalClique(activeTokens) {
  const k = activeTokens.length;
  if (k === 0) {
    return { strict: [], cliqueTokens: [], cliqueCells: [], conflicts: [] };
  }

  // Strict intersection across ALL active tokens
  let strict = activeTokens[0].cells;
  for (let i = 1; i < k; i++) {
    strict = intersectSorted(strict, activeTokens[i].cells);
    if (!strict.length) break;
  }

  // Exact TEXSPACE DFS / subset search: highest token cardinality, tie-break smallest S2 cell area
  let bestCount = 0;
  let bestCells = [];
  let bestMask = 0;

  const totalMasks = 1 << k;
  for (let mask = 1; mask < totalMasks; mask++) {
    let bits = 0;
    let cur = null;
    for (let i = 0; i < k; i++) {
      if (!(mask & (1 << i))) continue;
      bits++;
      cur = cur === null ? activeTokens[i].cells : intersectSorted(cur, activeTokens[i].cells);
      if (!cur.length) break;
    }
    if (!cur || !cur.length) continue;
    if (bits > bestCount || (bits === bestCount && cur.length < bestCells.length)) {
      bestCount = bits;
      bestCells = cur;
      bestMask = mask;
    }
  }

  const cliqueTokens = [];
  const conflicts = [];
  for (let i = 0; i < k; i++) {
    if (bestMask & (1 << i)) cliqueTokens.push(activeTokens[i]);
    else conflicts.push(activeTokens[i]);
  }
  return { strict, cliqueTokens, cliqueCells: bestCells, conflicts };
}

function initHilbertViz() {
  const gridCanvas = document.getElementById("hilbert-canvas");
  const barCanvas = document.getElementById("hilbert-bars");
  const togglesEl = document.getElementById("s2-token-toggles");
  const readoutEl = document.getElementById("s2-readout");
  const hoverEl = document.getElementById("s2-hover-info");
  const metaEl = document.getElementById("hilbert-meta");
  const regionEl = document.getElementById("s2-region-note");
  if (!gridCanvas || !barCanvas || !togglesEl) return;

  const gCtx = gridCanvas.getContext("2d");
  const bCtx = barCanvas.getContext("2d");
  const dpr = Math.min(window.devicePixelRatio || 1, 2);

  const GW = 540;
  const GH = 360;
  gridCanvas.width = GW * dpr;
  gridCanvas.height = GH * dpr;
  gCtx.scale(dpr, dpr);

  const BW = 540;
  const BH = 138;
  barCanvas.width = BW * dpr;
  barCanvas.height = BH * dpr;
  bCtx.scale(dpr, dpr);

  const LEVELS = {
    2: { s2: "S2 Level 8 · Regional Shards (4×4 = 16 cells)", cellKm: "~35 km" },
    3: { s2: "S2 Level 14 · Street Spatial Join (8×8 = 64 cells)", cellKm: "~560 m" },
    4: { s2: "S2 Level 18 · Block Cadastre (16×16 = 256 cells)", cellKm: "~35 m" },
  };

  let scenarioKey = "sf_conflict";
  let currentOrder = 3;
  let enabledSet = new Set();
  let hoveredD = null;
  let phase = 0;
  let palette = readThemePalette();

  // Cached layout geometry for crisp pointer hit-testing
  let gridGeom = { ox: 0, oy: 0, size: 0, n: 8, cell: 32 };
  let barGeom = { lx: 112, rx: BW - 16, total: 64 };
  let computed = { tokens: [], active: [], solution: null };

  window.addEventListener("texspace:themechange", () => {
    palette = readThemePalette();
    renderAllStatic();
  });

  function colorWithAlpha(hexOrRgb, alpha) {
    // Convert #rrggbb to rgba cleanly
    if (hexOrRgb.startsWith("#") && hexOrRgb.length === 7) {
      const r = parseInt(hexOrRgb.slice(1, 3), 16);
      const g = parseInt(hexOrRgb.slice(3, 5), 16);
      const b = parseInt(hexOrRgb.slice(5, 7), 16);
      return `rgba(${r}, ${g}, ${b}, ${alpha})`;
    }
    return hexOrRgb;
  }

  function loadScenario(key) {
    scenarioKey = key;
    const sc = S2_SCENARIOS[key] || S2_SCENARIOS.sf_conflict;
    enabledSet = new Set(sc.tokens.filter((t) => t.defaultOn).map((t) => t.id));
    hoveredD = null;
    document.querySelectorAll("[data-s2-scenario]").forEach((btn) => {
      btn.classList.toggle("active", btn.getAttribute("data-s2-scenario") === key);
    });
    if (regionEl) regionEl.textContent = sc.regionNote;
    recompute();
  }

  function recompute() {
    const sc = S2_SCENARIOS[scenarioKey];
    const n = 1 << currentOrder;
    const tokens = sc.tokens.map((t) => {
      const cells = rasterizeBoxes(n, t.boxes);
      return {
        ...t,
        cells,
        cellSet: new Set(cells),
        ranges: toRanges(cells),
        active: enabledSet.has(t.id),
      };
    });
    const active = tokens.filter((t) => t.active);
    const solution = solveMaximalClique(active);
    computed = { tokens, active, solution };
    renderTokenButtons();
    renderReadout();
    updateHoverText();
    renderAllStatic();
  }

  function renderTokenButtons() {
    togglesEl.innerHTML = computed.tokens
      .map((t) => {
        const rangeCount = t.ranges.length;
        return `
          <button type="button" class="s2-tok-btn color-${t.colorKey} ${t.active ? "on" : ""}" data-tok-id="${t.id}" aria-pressed="${t.active}">
            <span class="s2-tok-dot"></span>
            <span class="s2-tok-main">
              <span class="s2-tok-lbl mono">${t.label}</span>
              <span class="s2-tok-sub mono">${t.cells.length} cells &middot; ${rangeCount} Hilbert ${rangeCount === 1 ? "range" : "ranges"}</span>
            </span>
            <span class="s2-tok-state mono">${t.active ? "ON" : "OFF"}</span>
          </button>
        `;
      })
      .join("");

    togglesEl.querySelectorAll("[data-tok-id]").forEach((btn) => {
      btn.addEventListener("click", () => {
        const id = btn.getAttribute("data-tok-id");
        if (enabledSet.has(id)) enabledSet.delete(id);
        else enabledSet.add(id);
        recompute();
      });
    });
  }

  function renderReadout() {
    if (!readoutEl) return;
    const { active, solution } = computed;
    if (!active.length) {
      readoutEl.innerHTML = `<div class="s2-out-box"><div class="s2-out-title mono">No active tokens</div><p>Toggle one or more query tokens above to see their S2 CellUnions intersect.</p></div>`;
      return;
    }

    const strictCount = solution.strict.length;
    const cliqueLabels = solution.cliqueTokens.map((t) => `<code>${t.label}</code>`).join(" &cap; ");
    const conflictLabels = solution.conflicts.map((t) => `<code>${t.label}</code>`).join(", ");
    const cliqueRanges = toRanges(solution.cliqueCells).length;

    let statusHtml = "";
    if (!solution.cliqueCells.length) {
      statusHtml = `
        <div class="s2-out-box is-bad">
          <div class="s2-out-title mono">S2 INTERSECTION: &empty; (0 CELLS) &rarr; ABSTAIN</div>
          <p>No active token covers any valid S2 cell. TEXSPACE refuses to hallucinate a rooftop (<strong>0.0% FPR</strong>).</p>
        </div>
      `;
    } else if (solution.conflicts.length > 0) {
      statusHtml = `
        <div class="s2-out-box is-warn">
          <div class="s2-out-title mono">ALL-TOKEN AND: &empty; &rarr; CONFLICT RESCUED</div>
          <p>
            Full intersection is empty (pruned in 1 galloping pass). Maximal co-located clique: ${cliqueLabels} &rarr; <strong>${solution.cliqueCells.length} ${solution.cliqueCells.length === 1 ? "cell" : "cells"}</strong> (${cliqueRanges} Hilbert ${cliqueRanges === 1 ? "range" : "ranges"}).
          </p>
          <div class="s2-conflict-line mono">conflicting_tokens: [${conflictLabels}]</div>
        </div>
      `;
    } else {
      statusHtml = `
        <div class="s2-out-box is-ok">
          <div class="s2-out-title mono">EXACT S2 CONCORDANCE &middot; ${strictCount} ${strictCount === 1 ? "CELL" : "CELLS"} (${cliqueRanges} ${cliqueRanges === 1 ? "RANGE" : "RANGES"})</div>
          <p>
            ${cliqueLabels} overlap physically with <strong>0 conflicts</strong>. Next stage fetches only those ${cliqueRanges} contiguous Hilbert ${cliqueRanges === 1 ? "slice" : "slices"} via HTTP <code>206 Range</code>.
          </p>
        </div>
      `;
    }
    readoutEl.innerHTML = statusHtml;
  }

  function updateHoverText() {
    if (!hoverEl) return;
    const sc = S2_SCENARIOS[scenarioKey];
    if (hoveredD === null) {
      hoverEl.textContent = "Hover or tap any 2D cell or 1D Hilbert bar slice to inspect its S2 ID & token coverage";
      return;
    }
    const n = 1 << currentOrder;
    const [gx, gy] = d2xy(n, hoveredD);
    const s2Hex = fakeS2Hex(sc.s2Prefix, currentOrder, hoveredD);
    const hitTokens = computed.active.filter((t) => t.cellSet.has(hoveredD)).map((t) => t.label);
    const inClique = computed.solution && computed.solution.cliqueCells.includes(hoveredD);
    const covStr = hitTokens.length ? hitTokens.join(" ∩ ") : "none (pruned)";
    hoverEl.textContent = `Hilbert d=${hoveredD} (${gx},${gy}) · S2:${s2Hex} · covered by: ${covStr}${inClique ? " · ★ MAXIMAL HIT" : ""}`;
  }

  function drawBars() {
    const p = palette;
    const n = 1 << currentOrder;
    const total = n * n;
    bCtx.clearRect(0, 0, BW, BH);
    bCtx.fillStyle = p.bg;
    bCtx.fillRect(0, 0, BW, BH);

    const lx = 114;
    const rx = BW - 14;
    const barW = rx - lx;
    barGeom = { lx, rx, total };

    const tracks = [
      ...computed.tokens.map((t) => ({
        label: t.label.replace(/^[^=]+="/, "").replace(/"$/, ""),
        color: p[t.colorKey] || p.blue,
        cells: t.active ? t.cells : [],
        active: t.active,
        isHit: false,
      })),
      {
        label: "S2 CLIQUE",
        color: p.green,
        cells: computed.solution ? computed.solution.cliqueCells : [],
        active: true,
        isHit: true,
      },
    ];

    const topPad = 18;
    const rowH = (BH - topPad - 16) / tracks.length;

    // Header
    bCtx.font = '600 9.5px "IBM Plex Mono", monospace';
    bCtx.fillStyle = p.muted;
    bCtx.fillText("1D SORTED u64 HILBERT INTERVALS (d = 0 .. " + (total - 1) + ")", lx, 12);

    tracks.forEach((tr, idx) => {
      const y = topPad + idx * rowH;
      const trackY = y + Math.max(2, (rowH - 11) / 2);
      const trackH = Math.min(11, rowH - 5);

      bCtx.font = tr.isHit ? '700 10px "IBM Plex Mono", monospace' : '500 10px "IBM Plex Mono", monospace';
      bCtx.fillStyle = tr.isHit ? p.green : tr.active ? p.text : p.muted;
      bCtx.fillText(tr.label.slice(0, 14), 10, trackY + trackH - 1.5);

      // Track background
      bCtx.fillStyle = p.isLight ? "rgba(15, 23, 42, 0.06)" : "rgba(148, 163, 184, 0.08)";
      bCtx.fillRect(lx, trackY, barW, trackH);

      // Draw contiguous Hilbert ranges
      const ranges = toRanges(tr.cells);
      bCtx.fillStyle = tr.isHit ? p.green : colorWithAlpha(tr.color, tr.active ? 0.82 : 0.15);
      for (const [s, e] of ranges) {
        const x0 = lx + (s / total) * barW;
        const w = Math.max(2.5, ((e - s + 1) / total) * barW);
        bCtx.fillRect(x0, trackY, w, trackH);
      }
    });

    // Crosshair for hovered Hilbert index d
    if (hoveredD !== null && hoveredD >= 0 && hoveredD < total) {
      const hx = lx + ((hoveredD + 0.5) / total) * barW;
      bCtx.strokeStyle = p.text;
      bCtx.lineWidth = 1.4;
      bCtx.beginPath();
      bCtx.moveTo(hx, topPad - 2);
      bCtx.lineTo(hx, BH - 12);
      bCtx.stroke();
    }

    // Bottom axis ticks
    bCtx.font = '500 9px "IBM Plex Mono", monospace';
    bCtx.fillStyle = p.muted;
    bCtx.fillText("d=0", lx, BH - 3);
    bCtx.fillText(`d=${total >> 1}`, lx + barW / 2 - 12, BH - 3);
    bCtx.fillText(`d=${total - 1}`, rx - 28, BH - 3);
  }

  function drawGrid() {
    const p = palette;
    const n = 1 << currentOrder;
    const total = n * n;
    gCtx.clearRect(0, 0, GW, GH);
    gCtx.fillStyle = p.bg;
    gCtx.fillRect(0, 0, GW, GH);

    const pad = 22;
    const size = Math.min(GW - pad * 2, GH - pad * 2 - 12);
    const ox = (GW - size) / 2;
    const oy = (GH - size) / 2 - 4;
    const cell = size / n;
    gridGeom = { ox, oy, size, n, cell };

    const cliqueSet = new Set(computed.solution ? computed.solution.cliqueCells : []);

    // Paint each S2 quad cell
    for (let gx = 0; gx < n; gx++) {
      for (let gy = 0; gy < n; gy++) {
        const d = xy2d(n, gx, gy);
        const x = ox + gx * cell;
        const y = oy + gy * cell;

        // Layer active token colors
        for (const tok of computed.active) {
          if (tok.cellSet.has(d)) {
            const c = p[tok.colorKey] || p.blue;
            gCtx.fillStyle = colorWithAlpha(c, p.isLight ? 0.22 : 0.20);
            gCtx.fillRect(x, y, cell, cell);
          }
        }

        // Winning S2 CellUnion intersection highlight
        const isHit = cliqueSet.has(d);
        if (isHit) {
          gCtx.fillStyle = colorWithAlpha(p.green, p.isLight ? 0.42 : 0.38);
          gCtx.fillRect(x, y, cell, cell);
        }

        // Cell grid border
        const isHover = hoveredD === d;
        gCtx.strokeStyle = isHover ? p.text : isHit ? p.green : p.gridStroke;
        gCtx.lineWidth = isHover ? 2.2 : isHit ? 1.7 : 0.7;
        gCtx.strokeRect(x + 0.35, y + 0.35, cell - 0.7, cell - 0.7);
      }
    }

    // Draw base Hilbert curve
    gCtx.beginPath();
    for (let d = 0; d < total; d++) {
      const [gx, gy] = d2xy(n, d);
      const cx = ox + (gx + 0.5) * cell;
      const cy = oy + (gy + 0.5) * cell;
      if (d === 0) gCtx.moveTo(cx, cy);
      else gCtx.lineTo(cx, cy);
    }
    gCtx.strokeStyle = p.curveStroke;
    gCtx.lineWidth = currentOrder === 4 ? 0.9 : 1.35;
    gCtx.stroke();

    // Animated signal pulse along the Hilbert curve
    const pulseLen = Math.max(4, Math.floor(total * 0.14));
    const head = Math.floor(phase) % total;
    gCtx.beginPath();
    for (let k = 0; k < pulseLen; k++) {
      const d = (head + k) % total;
      const [gx, gy] = d2xy(n, d);
      const cx = ox + (gx + 0.5) * cell;
      const cy = oy + (gy + 0.5) * cell;
      if (k === 0) gCtx.moveTo(cx, cy);
      else gCtx.lineTo(cx, cy);
    }
    gCtx.strokeStyle = colorWithAlpha(p.blue, 0.85);
    gCtx.lineWidth = currentOrder === 4 ? 1.5 : 2.1;
    gCtx.stroke();

    // Emphasize intersected cells with crisp emerald pins
    for (const d of cliqueSet) {
      const [gx, gy] = d2xy(n, d);
      const cx = ox + (gx + 0.5) * cell;
      const cy = oy + (gy + 0.5) * cell;
      gCtx.beginPath();
      gCtx.arc(cx, cy, Math.max(2.6, cell * 0.16), 0, Math.PI * 2);
      gCtx.fillStyle = p.green;
      gCtx.fill();
    }

    // Hovered cell ring
    if (hoveredD !== null && hoveredD >= 0 && hoveredD < total) {
      const [hx, hy] = d2xy(n, hoveredD);
      const cx = ox + (hx + 0.5) * cell;
      const cy = oy + (hy + 0.5) * cell;
      gCtx.beginPath();
      gCtx.arc(cx, cy, Math.max(6, cell * 0.38), 0, Math.PI * 2);
      gCtx.strokeStyle = p.text;
      gCtx.lineWidth = 1.6;
      gCtx.stroke();
    }

    // Bottom caption
    gCtx.font = '500 10px "IBM Plex Mono", monospace';
    gCtx.fillStyle = p.muted;
    gCtx.fillText(`2D S2 HILBERT QUAD · ORDER ${currentOrder} (${n}×${n} = ${total} CELLS)`, ox, GH - 7);
  }

  function renderAllStatic() {
    drawGrid();
    drawBars();
  }

  // Pointer scrubbing on 2D grid -> updates 1D bar crosshair
  function handleGridPointer(ev) {
    const rect = gridCanvas.getBoundingClientRect();
    const px = ((ev.clientX - rect.left) / rect.width) * GW;
    const py = ((ev.clientY - rect.top) / rect.height) * GH;
    const gx = Math.floor((px - gridGeom.ox) / gridGeom.cell);
    const gy = Math.floor((py - gridGeom.oy) / gridGeom.cell);
    if (gx >= 0 && gx < gridGeom.n && gy >= 0 && gy < gridGeom.n) {
      hoveredD = xy2d(gridGeom.n, gx, gy);
    } else {
      hoveredD = null;
    }
    updateHoverText();
    renderAllStatic();
  }

  // Pointer scrubbing on 1D Hilbert bar -> traces 2D Hilbert curve!
  function handleBarPointer(ev) {
    const rect = barCanvas.getBoundingClientRect();
    const px = ((ev.clientX - rect.left) / rect.width) * BW;
    if (px >= barGeom.lx && px <= barGeom.rx) {
      const frac = (px - barGeom.lx) / (barGeom.rx - barGeom.lx);
      hoveredD = Math.min(barGeom.total - 1, Math.max(0, Math.floor(frac * barGeom.total)));
    } else {
      hoveredD = null;
    }
    updateHoverText();
    renderAllStatic();
  }

  gridCanvas.addEventListener("pointermove", handleGridPointer);
  gridCanvas.addEventListener("pointerdown", handleGridPointer);
  gridCanvas.addEventListener("pointerleave", () => {
    hoveredD = null;
    updateHoverText();
    renderAllStatic();
  });

  barCanvas.addEventListener("pointermove", handleBarPointer);
  barCanvas.addEventListener("pointerdown", handleBarPointer);
  barCanvas.addEventListener("pointerleave", () => {
    hoveredD = null;
    updateHoverText();
    renderAllStatic();
  });

  // Scenario & Hilbert order switchers
  document.querySelectorAll("[data-s2-scenario]").forEach((btn) => {
    btn.addEventListener("click", () => loadScenario(btn.getAttribute("data-s2-scenario")));
  });

  document.querySelectorAll("[data-hilbert]").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("[data-hilbert]").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      currentOrder = Number(btn.getAttribute("data-hilbert")) || 3;
      hoveredD = null;
      if (metaEl && LEVELS[currentOrder]) {
        metaEl.textContent = `${LEVELS[currentOrder].s2} · ${LEVELS[currentOrder].cellKm}`;
      }
      recompute();
    });
  });

  const reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
  function tick() {
    drawGrid();
    if (!reduceMotion) {
      phase += currentOrder === 4 ? 0.72 : 0.24;
      requestAnimationFrame(tick);
    }
  }

  loadScenario("sf_conflict");
  tick();
}

// ---------------------------------------------------------------------------
// 2. Interactive Rooftop & Cadastral Snapping Blueprint
// ---------------------------------------------------------------------------
function initSnapDemo() {
  const btns = document.querySelectorAll("[data-snap-mode]");
  const pins = document.querySelectorAll(".snap-pin");
  const vectors = document.querySelectorAll(".snap-vector");
  const errCircles = document.querySelectorAll(".snap-err-circle");
  const metricEl = document.getElementById("snap-metric");
  const modeNoteEl = document.getElementById("snap-mode-note");
  if (!btns.length) return;

  function setMode(mode) {
    const snapped = mode === "rooftop";
    btns.forEach((b) => {
      b.classList.remove("active", "active-em");
      if (b.getAttribute("data-snap-mode") === mode) {
        b.classList.add(snapped ? "active-em" : "active");
      }
    });

    pins.forEach((pin) => {
      const dx = snapped ? Number(pin.getAttribute("data-dx")) : 0;
      const dy = snapped ? Number(pin.getAttribute("data-dy")) : 0;
      pin.style.transform = `translate(${dx}px, ${dy}px)`;
    });
    vectors.forEach((v) => {
      v.style.opacity = snapped ? "0.92" : "0";
    });
    errCircles.forEach((c) => {
      c.setAttribute("r", snapped ? "9" : "24");
      c.setAttribute("class", snapped ? "snap-err-circle snapped" : "snap-err-circle road");
    });

    if (metricEl) {
      metricEl.textContent = snapped
        ? "2.6 m reverse median · exact rooftop"
        : "35–45 m road-centerline offset";
      metricEl.classList.toggle("is-warn", !snapped);
    }
    if (modeNoteEl) {
      modeNoteEl.textContent = snapped
        ? "4-tier cascade: cadastral parcel APN → exact rooftop (529.8M) → ranged anchor → polyline"
        : "Classic linear interpolation along OSM/TIGER road centerline — lands in asphalt";
    }
  }

  btns.forEach((b) =>
    b.addEventListener("click", () => setMode(b.getAttribute("data-snap-mode")))
  );
  setMode("rooftop");
}

// ---------------------------------------------------------------------------
// 3. Parse-First vs. TEXSPACE Spatial-First Execution Trace Switcher
// ---------------------------------------------------------------------------
const TRACES = {
  conflict: {
    query: "4865 Mission St Apt 4B 94112 Sacramento",
    parseBadge: "Misrouted",
    parseSteps: [
      "<strong>1. Blind CRF tagging:</strong> Locks labels before checking Earth &rarr; <code>house=4865</code>, <code>road=Mission St</code>, <code>postcode=94112</code>, <code>city=Sacramento</code>.",
      "<strong>2. Filtered DB query:</strong> Restricts search to <code>city='Sacramento'</code> (where <code>94112</code> and <code>4865 Mission St</code> do not exist).",
      "<strong>3. Cascading fallback:</strong> Drops postcode or house number and falls back to a Sacramento centroid or unrelated street.",
    ],
    parseVerdict: "<strong>Result:</strong> Wrong city (~140 km error) or empty miss — never flags why the address broke.",
    texBadge: "Rescued · Parcel APN",
    texSteps: [
      "<strong>1. Span S2 lookup (no tagger):</strong> Extracts <code>#4865</code> + <code>Apt 4B</code>; fetches S2 CellUnions for <code>mission st</code>, <code>94112</code>, and <code>sacramento</code>.",
      "<strong>2. Galloping S2 DFS:</strong> <code>S2(mission st) &cap; S2(94112)</code> hits 1 San Francisco block; <code>S2(94112) &cap; S2(sacramento) = &empty;</code> (pruned instantly).",
      "<strong>3. Parcel resolution:</strong> Maximal co-located clique snaps to SF cadastral parcel <code>6272-015B</code> and tags the disjoint token.",
    ],
    texVerdict: "<strong>Result:</strong> <code>4865 Mission St Apt 4B, San Francisco, CA 94112</code> &middot; <code>conflicting_tokens: [&quot;sacramento&quot;]</code>",
  },
  swap: {
    query: "Washington St, Lincoln",
    parseBadge: "50/50 Guess",
    parseSteps: [
      "<strong>1. Ambiguous token roles:</strong> <code>Washington</code> is a state, capital city, county, and street; <code>Lincoln</code> is a city, county, and street.",
      "<strong>2. Fragile order assumption:</strong> Statistical parsers lean on comma position and US-centric training priors; swapped order (<code>Lincoln Washington St</code>) flips the tags.",
      "<strong>3. Single hypothesis committed:</strong> If the tagger guesses wrong, downstream Elasticsearch/PostGIS queries the wrong field.",
    ],
    parseVerdict: "<strong>Result:</strong> Sensitive to word order, missing commas, and international street-after-city conventions.",
    texBadge: "All Overlaps Tested",
    texSteps: [
      "<strong>1. Order-independent spans:</strong> Looks up S2 CellUnions for both <code>washington st</code> (streets) and <code>lincoln</code> (cities/admins) without committing roles first.",
      "<strong>2. Simultaneous S2 intersection:</strong> Evaluates every physically co-located pair — <code>Washington St</code> inside <code>Lincoln, NE</code>, <code>Lincoln, MA</code>, <code>Lincoln, UK</code> — pruning non-overlapping candidates in nanoseconds.",
      "<strong>3. GBDT + focus ranking:</strong> Scores exact span coverage, street/admin concordance, prominence, and optional viewport focus.",
    ],
    texVerdict: "<strong>Result:</strong> Identical spatial candidates whether typed <code>Washington St, Lincoln</code> or <code>Lincoln Washington St</code>.",
  },
  fake: {
    query: "99999 Qzxwvut Pkwy, Nonexistentia",
    parseBadge: "Hallucination Risk",
    parseSteps: [
      "<strong>1. Plausible-looking tags:</strong> Parser happily labels <code>house=99999</code>, <code>road=Qzxwvut Pkwy</code>, <code>city=Nonexistentia</code>.",
      "<strong>2. Fuzzy partial fallback:</strong> Full-text engines match a stray token or suffix (<code>Pkwy</code>) and silently return an unrelated road with high confidence.",
      "<strong>3. False confidence:</strong> Commercial benchmarks show up to <strong>30% hallucination FPR</strong> on gibberish &amp; fake streets.",
    ],
    parseVerdict: "<strong>Result:</strong> Downstream shipping label prints a real lat/lon for a street that does not exist.",
    texBadge: "0.0% FPR · Honest Abstain",
    texSteps: [
      "<strong>1. Exact + bounded fuzzy lookup:</strong> <code>qzxwvut pkwy</code> and <code>nonexistentia</code> yield zero exact or bounded Damerau-Levenshtein matches.",
      "<strong>2. S2 intersection collapses:</strong> Zero surviving spatial cliques exist across all 128 global shards.",
      "<strong>3. Calibrated abstention:</strong> Returns <code>count: 0</code> in search and <code>status: &quot;unverified&quot;</code>, <code>deliverable: false</code>, <code>confidence: 0.0</code> in verify (<strong>0.008 ECE</strong>).",
    ],
    texVerdict: "<strong>Result:</strong> Clean abstention (<code>0 results</code>, <strong>0.0% hallucination FPR</strong> across 30/30 unmatchable blind queries).",
  },
};

function initTraceCompare() {
  const container = document.getElementById("trace-compare");
  const pills = Array.from(document.querySelectorAll("[data-trace]"));
  if (!container || !pills.length) return;

  function renderTrace(key) {
    const t = TRACES[key] || TRACES.conflict;
    pills.forEach((b) => b.classList.toggle("active", b.dataset.trace === key));
    container.innerHTML = `
      <div class="trace-col">
        <div class="trace-col-head">
          <h3>Parse-First (libpostal / Pelias / Nominatim)</h3>
          <span class="trace-badge bad mono">${t.parseBadge}</span>
        </div>
        <div class="trace-query-bar mono">input: &quot;${t.query}&quot;</div>
        <ul class="trace-steps">${t.parseSteps.map((s) => `<li>${s}</li>`).join("")}</ul>
        <div class="trace-verdict bad">${t.parseVerdict}</div>
      </div>
      <div class="trace-col is-tex">
        <div class="trace-col-head">
          <h3>TEXSPACE Spatial-First (texspace)</h3>
          <span class="trace-badge ok mono">${t.texBadge}</span>
        </div>
        <div class="trace-query-bar mono">input: &quot;${t.query}&quot;</div>
        <ul class="trace-steps">${t.texSteps.map((s) => `<li>${s}</li>`).join("")}</ul>
        <div class="trace-verdict ok">${t.texVerdict}</div>
      </div>
    `;
  }

  pills.forEach((b) => b.addEventListener("click", () => renderTrace(b.dataset.trace)));
  renderTrace("conflict");
}

initHilbertViz();
initSnapDemo();
initTraceCompare();
