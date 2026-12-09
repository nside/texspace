/**
 * texspace.dev/how-it-works — Interactive S2 Hilbert-Curve Spatial Join canvas
 * and Cadastral/Rooftop Snapping SVG toggle (dark & light theme aware).
 */

function readThemePalette() {
  const cs = getComputedStyle(document.documentElement);
  const isLight = document.documentElement.getAttribute("data-theme") === "light";
  const get = (v, fb) => (cs.getPropertyValue(v) || "").trim() || fb;
  return {
    isLight,
    bg: get("--code-bg", isLight ? "#f8fafc" : "#080b11"),
    cardBg: isLight ? "rgba(255, 255, 255, 0.94)" : "rgba(14, 22, 36, 0.92)",
    cardStroke: isLight ? "rgba(15, 23, 42, 0.14)" : "rgba(148, 163, 184, 0.20)",
    gridStroke: isLight ? "rgba(15, 23, 42, 0.10)" : "rgba(148, 163, 184, 0.12)",
    text: get("--text", isLight ? "#0f172a" : "#eef1f5"),
    muted: get("--fg-muted", isLight ? "#475569" : "#94a3b8"),
    blue: get("--accent-blue", isLight ? "#0284c7" : "#38bdf8"),
    green: get("--accent-green", isLight ? "#059669" : "#34d399"),
    amber: get("--accent-amber", isLight ? "#b45309" : "#fbbf24"),
    rose: get("--accent-rose", isLight ? "#e11d48" : "#fb7185"),
  };
}

// ---------------------------------------------------------------------------
// 1. Mathematical S2 Hilbert-Curve Spatial Join Canvas
// ---------------------------------------------------------------------------
function initHilbertViz() {
  const canvas = document.getElementById("hilbert-canvas");
  if (!canvas) return;
  const ctx = canvas.getContext("2d");
  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  const W = 560;
  const H = 340;
  canvas.width = W * dpr;
  canvas.height = H * dpr;
  ctx.scale(dpr, dpr);

  function d2xy(n, d) {
    let x = 0;
    let y = 0;
    let t = d;
    for (let s = 1; s < n; s <<= 1) {
      const rx = 1 & (t >> 1);
      const ry = 1 & (t ^ rx);
      if (ry === 0) {
        if (rx === 1) {
          x = s - 1 - x;
          y = s - 1 - y;
        }
        const tmp = x;
        x = y;
        y = tmp;
      }
      x += s * rx;
      y += s * ry;
      t >>= 2;
    }
    return [x, y];
  }

  const LEVELS = {
    2: { s2: "S2 Level 8 · Regional Shard Routing", cellKm: "~35 km" },
    3: { s2: "S2 Level 14 · Street × Postal Spatial Join", cellKm: "~560 m" },
    4: { s2: "S2 Level 18 · Block / Rooftop Cadastre", cellKm: "~35 m" },
  };

  let currentOrder = 3;
  let phase = 0;
  let palette = readThemePalette();
  window.addEventListener("texspace:themechange", () => {
    palette = readThemePalette();
  });

  const infoEl = document.getElementById("hilbert-meta");
  document.querySelectorAll("[data-hilbert]").forEach((btn) => {
    btn.addEventListener("click", () => {
      document.querySelectorAll("[data-hilbert]").forEach((b) => b.classList.remove("active"));
      btn.classList.add("active");
      currentOrder = Number(btn.getAttribute("data-hilbert")) || 3;
      if (infoEl && LEVELS[currentOrder]) {
        infoEl.textContent = `${LEVELS[currentOrder].s2} (${LEVELS[currentOrder].cellKm} / cell)`;
      }
    });
  });

  const reduceMotion = window.matchMedia && window.matchMedia("(prefers-reduced-motion: reduce)").matches;

  function draw() {
    const p = palette;
    ctx.clearRect(0, 0, W, H);
    ctx.fillStyle = p.bg;
    ctx.fillRect(0, 0, W, H);

    const n = 1 << currentOrder;
    const padX = 110;
    const padY = 24;
    const size = Math.min(W - padX * 2, H - padY * 2);
    const ox = (W - size) / 2 - 58;
    const oy = (H - size) / 2 - 4;
    const cell = size / n;

    const total = n * n;
    const targetD = Math.floor(total * 0.67);
    const [tx, ty] = d2xy(n, targetD);

    // Draw S2 quad grid cells
    for (let gx = 0; gx < n; gx++) {
      for (let gy = 0; gy < n; gy++) {
        const x = ox + gx * cell;
        const y = oy + gy * cell;
        const isStreetBand = gy === ty || (Math.abs(gy - ty) === 1 && gx >= tx - 1 && gx <= tx + 1);
        const isPostalBand = gx === tx || (Math.abs(gx - tx) === 1 && gy >= ty - 1 && gy <= ty + 1);
        const isHit = gx === tx && gy === ty;

        if (isHit) {
          ctx.fillStyle = p.isLight ? "rgba(5, 150, 105, 0.28)" : "rgba(52, 211, 153, 0.32)";
          ctx.fillRect(x, y, cell, cell);
        } else if (isStreetBand && isPostalBand) {
          ctx.fillStyle = p.isLight ? "rgba(2, 132, 199, 0.16)" : "rgba(56, 189, 248, 0.16)";
          ctx.fillRect(x, y, cell, cell);
        } else if (isStreetBand) {
          ctx.fillStyle = p.isLight ? "rgba(2, 132, 199, 0.09)" : "rgba(56, 189, 248, 0.08)";
          ctx.fillRect(x, y, cell, cell);
        } else if (isPostalBand) {
          ctx.fillStyle = p.isLight ? "rgba(180, 83, 9, 0.09)" : "rgba(251, 191, 36, 0.08)";
          ctx.fillRect(x, y, cell, cell);
        }

        ctx.strokeStyle = isHit ? p.green : p.gridStroke;
        ctx.lineWidth = isHit ? 1.8 : 0.75;
        ctx.strokeRect(x, y, cell, cell);
      }
    }

    // Draw Hilbert space-filling curve
    ctx.beginPath();
    for (let d = 0; d < total; d++) {
      const [gx, gy] = d2xy(n, d);
      const cx = ox + (gx + 0.5) * cell;
      const cy = oy + (gy + 0.5) * cell;
      if (d === 0) ctx.moveTo(cx, cy);
      else ctx.lineTo(cx, cy);
    }
    ctx.strokeStyle = p.isLight ? "rgba(2, 132, 199, 0.36)" : "rgba(56, 189, 248, 0.34)";
    ctx.lineWidth = currentOrder === 4 ? 1.0 : 1.5;
    ctx.stroke();

    // Animated pulse traveling along the Hilbert curve
    const pulseLen = Math.max(4, Math.floor(total * 0.14));
    const head = Math.floor(phase) % total;
    ctx.beginPath();
    for (let k = 0; k < pulseLen; k++) {
      const d = (head + k) % total;
      const [gx, gy] = d2xy(n, d);
      const cx = ox + (gx + 0.5) * cell;
      const cy = oy + (gy + 0.5) * cell;
      if (k === 0) ctx.moveTo(cx, cy);
      else ctx.lineTo(cx, cy);
    }
    ctx.strokeStyle = p.blue;
    ctx.lineWidth = 2.1;
    ctx.stroke();

    // Highlight intersected rooftop cell center
    const hcx = ox + (tx + 0.5) * cell;
    const hcy = oy + (ty + 0.5) * cell;
    ctx.beginPath();
    ctx.arc(hcx, hcy, Math.max(4, cell * 0.24), 0, Math.PI * 2);
    ctx.fillStyle = p.green;
    ctx.fill();
    ctx.beginPath();
    ctx.arc(hcx, hcy, Math.max(8, cell * 0.45), 0, Math.PI * 2);
    ctx.strokeStyle = p.green;
    ctx.globalAlpha = 0.55;
    ctx.lineWidth = 1.25;
    ctx.stroke();
    ctx.globalAlpha = 1;

    // Right-hand S2 CellUnion DFS readout
    const lx = ox + size + 18;
    const boxW = 154;
    ctx.font = '600 10.5px "IBM Plex Mono", monospace';
    ctx.fillStyle = p.muted;
    ctx.fillText("S2 CELLUNION INTERSECT", lx, oy + 14);

    const items = [
      { color: p.blue, label: 'street="mission"', count: "184 S2 cells" },
      { color: p.amber, label: 'postal="94112"', count: "23 S2 cells" },
      { color: p.green, label: "S2 AND → SF hit", count: "1 cell · #4865" },
      { color: p.rose, label: 'token="oakland"', count: "0 overlap → conflict" },
    ];
    items.forEach((it, idx) => {
      const iy = oy + 26 + idx * 65;
      ctx.fillStyle = p.cardBg;
      ctx.strokeStyle = p.cardStroke;
      ctx.lineWidth = 1;
      ctx.fillRect(lx, iy, boxW, 54);
      ctx.strokeRect(lx, iy, boxW, 54);

      ctx.fillStyle = it.color;
      ctx.fillRect(lx + 9, iy + 13, 7, 7);
      ctx.font = '600 10.5px "IBM Plex Mono", monospace';
      ctx.fillStyle = p.text;
      ctx.fillText(it.label, lx + 22, iy + 20);
      ctx.font = '500 10px "IBM Plex Mono", monospace';
      ctx.fillStyle = it.color;
      ctx.fillText(it.count, lx + 22, iy + 39);
    });

    // Bottom axis note
    ctx.font = '500 10px "IBM Plex Mono", monospace';
    ctx.fillStyle = p.muted;
    ctx.fillText(`HILBERT ORDER ${currentOrder} · ${total} CELLS · 64-BIT S2 HILBERT IDs`, ox, H - 8);

    if (!reduceMotion) {
      phase += currentOrder === 4 ? 0.75 : 0.25;
      requestAnimationFrame(draw);
    }
  }
  draw();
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

initHilbertViz();
initSnapDemo();
