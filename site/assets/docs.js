import { Texspace } from "../sdk/index.js?v=24";

const TXG_URL = "https://shards.texspace.dev/txg/v2";

let clientPromise = null;
let demoOverlayMounted = false;

const DEMO_OVERLAY_GEOJSON = {
  type: "FeatureCollection",
  features: [
    {
      type: "Feature",
      id: "WH-SF-01",
      properties: {
        name: "Acme Excelsior Fulfillment Center",
        category: "warehouse",
        address: "4850 Mission St, San Francisco, CA",
        dock_doors: 12,
        cold_storage: true,
      },
      geometry: { type: "Point", coordinates: [-122.4371, 37.7209] },
    },
    {
      type: "Feature",
      id: "EV-PA-02",
      properties: {
        name: "Acme Palo Alto Superhub",
        category: "charger",
        address: "2750 Middlefield Rd, Palo Alto, CA",
        stalls: 16,
        max_kw: 350,
      },
      geometry: { type: "Point", coordinates: [-122.1325, 37.4342] },
    },
    {
      type: "Feature",
      id: "ST-LDN-03",
      properties: {
        name: "Acme Whitehall Flagship",
        category: "store",
        address: "12 Whitehall, London",
        hours: "09:00-21:00",
      },
      geometry: { type: "Point", coordinates: [-0.126, 51.5045] },
    },
  ],
};

function getClient() {
  if (!clientPromise) {
    clientPromise = Texspace.open(TXG_URL);
  }
  return clientPromise;
}

function fmtStats(res) {
  const rs = res?.range_stats;
  if (!rs) return `${res?.elapsed_ms ?? 0} ms`;
  const kb = ((rs.bytes_fetched || 0) / 1024).toFixed(0);
  return `${res.elapsed_ms ?? 0} ms · ${rs.rtt_rounds ?? 0} RTTs · ${rs.range_requests ?? 0} ranges · ${kb} KB · ${rs.cache_hits ?? 0} cache hits`;
}

// 1. Copy buttons on every code block
function initCopyButtons() {
  document.querySelectorAll(".docs-code-block").forEach((block) => {
    const btn = block.querySelector(".docs-copy-btn");
    const pre = block.querySelector("pre");
    if (!btn || !pre) return;
    btn.addEventListener("click", async () => {
      try {
        await navigator.clipboard.writeText(pre.textContent || "");
        const prev = btn.textContent;
        btn.textContent = "Copied";
        btn.classList.add("copied");
        setTimeout(() => {
          btn.textContent = prev;
          btn.classList.remove("copied");
        }, 1400);
      } catch {
        btn.textContent = "Failed";
      }
    });
  });
}

// 2. Tabbed code examples
function initCodeTabs() {
  document.querySelectorAll(".docs-tabs").forEach((group) => {
    const buttons = [...group.querySelectorAll(".docs-tab-btn")];
    const panels = [...group.querySelectorAll(".docs-tab-panel")];
    buttons.forEach((btn, idx) => {
      btn.addEventListener("click", () => {
        buttons.forEach((b, i) => {
          b.classList.toggle("active", i === idx);
          b.setAttribute("aria-selected", i === idx ? "true" : "false");
        });
        panels.forEach((p, i) => {
          p.hidden = i !== idx;
        });
      });
    });
  });
}

// 3. Sidebar search filter + Cmd/Ctrl+K shortcut
function initSidebarSearch() {
  const input = document.getElementById("docs-search");
  const nav = document.getElementById("docs-nav");
  if (!input || !nav) return;

  const groups = [...nav.querySelectorAll(".docs-nav-group")];
  const links = [...nav.querySelectorAll("a[href^='#']")];

  function applyFilter() {
    const q = input.value.trim().toLowerCase();
    for (const g of groups) {
      let visible = 0;
      g.querySelectorAll("a").forEach((a) => {
        const hay = `${a.textContent} ${a.dataset.keywords || ""}`.toLowerCase();
        const match = !q || hay.includes(q);
        a.style.display = match ? "" : "none";
        if (match) visible++;
      });
      g.style.display = visible > 0 ? "" : "none";
    }
  }

  input.addEventListener("input", applyFilter);
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      const first = links.find((a) => a.style.display !== "none");
      if (first) {
        first.click();
        input.blur();
      }
    } else if (e.key === "Escape") {
      input.value = "";
      applyFilter();
      input.blur();
    }
  });

  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      input.focus();
      input.select();
    }
  });

  // Mobile nav toggle
  const mobileBtn = document.getElementById("docs-mobile-toggle");
  const sidebar = document.getElementById("docs-sidebar");
  if (mobileBtn && sidebar) {
    mobileBtn.addEventListener("click", () => {
      sidebar.classList.toggle("open");
    });
    links.forEach((a) => {
      a.addEventListener("click", () => sidebar.classList.remove("open"));
    });
  }
}

// 4. Scrollspy for sidebar & right TOC
function initScrollSpy() {
  const sections = [...document.querySelectorAll("section.docs-section[id]")];
  const navLinks = [...document.querySelectorAll("#docs-nav a[href^='#'], #docs-toc a[href^='#']")];
  if (!sections.length || !navLinks.length) return;

  const byId = new Map();
  navLinks.forEach((a) => {
    const id = a.getAttribute("href").slice(1);
    if (!byId.has(id)) byId.set(id, []);
    byId.get(id).push(a);
  });

  const setActive = (id) => {
    navLinks.forEach((a) => a.classList.remove("active"));
    (byId.get(id) || []).forEach((a) => a.classList.add("active"));
  };

  const obs = new IntersectionObserver(
    (entries) => {
      const visible = entries
        .filter((e) => e.isIntersecting)
        .sort((a, b) => a.boundingClientRect.top - b.boundingClientRect.top);
      if (visible.length) {
        setActive(visible[0].target.id);
      }
    },
    { rootMargin: "-84px 0px -65% 0px", threshold: 0.01 }
  );

  sections.forEach((s) => obs.observe(s));
}

// 5. Interactive Live WASM Sandboxes (0 backend servers!)
function initSandboxes() {
  // Sandbox A: Fuzzy Search & Address Verification
  const searchInput = document.getElementById("sb-search-input");
  const searchMode = document.getElementById("sb-search-mode");
  const searchBtn = document.getElementById("sb-search-run");
  const searchMeta = document.getElementById("sb-search-meta");
  const searchOut = document.getElementById("sb-search-out");

  async function runSearchSandbox() {
    const q = searchInput.value.trim();
    if (!q) return;
    const mode = searchMode.value;
    searchBtn.disabled = true;
    searchMeta.textContent = "Fetching compressed TXG blocks via HTTP 206…";
    try {
      const geo = await getClient();
      const res =
        mode === "verify"
          ? await geo.verify(q)
          : mode === "autocomplete"
            ? await geo.autocomplete(q, { limit: 4 })
            : await geo.search(q, { limit: 3 });
      searchMeta.textContent = fmtStats(res);
      searchOut.textContent = JSON.stringify(res, null, 2);
    } catch (err) {
      searchMeta.textContent = "Error";
      searchOut.textContent = String(err?.message || err);
    } finally {
      searchBtn.disabled = false;
    }
  }

  if (searchBtn) {
    searchBtn.addEventListener("click", runSearchSandbox);
    searchInput.addEventListener("keydown", (e) => e.key === "Enter" && runSearchSandbox());
    document.querySelectorAll("[data-sb-search]").forEach((chip) => {
      chip.addEventListener("click", () => {
        searchInput.value = chip.dataset.sbSearch;
        if (chip.dataset.sbMode) searchMode.value = chip.dataset.sbMode;
        runSearchSandbox();
      });
    });
  }

  // Sandbox B: Live TXGL Spatial Join & Parallel enrich()
  const enrLat = document.getElementById("sb-enr-lat");
  const enrLon = document.getElementById("sb-enr-lon");
  const enrBtn = document.getElementById("sb-enr-run");
  const enrMeta = document.getElementById("sb-enr-meta");
  const enrOut = document.getElementById("sb-enr-out");

  async function runEnrichSandbox() {
    const lat = Number(enrLat.value);
    const lon = Number(enrLon.value);
    if (!Number.isFinite(lat) || !Number.isFinite(lon)) return;
    enrBtn.disabled = true;
    enrMeta.textContent = "Running parallel reverse + tz.txg + us_states.txg + world_countries.txg…";
    try {
      const geo = await getClient();
      const res = await geo.enrich(lat, lon, {
        reverse: true,
        timezone: true,
        spatial: true,
        layers: ["layers/us_states.txg", "layers/world_countries.txg"],
      });
      enrMeta.textContent = fmtStats(res);
      enrOut.textContent = JSON.stringify(res, null, 2);
    } catch (err) {
      enrMeta.textContent = "Error";
      enrOut.textContent = String(err?.message || err);
    } finally {
      enrBtn.disabled = false;
    }
  }

  if (enrBtn) {
    enrBtn.addEventListener("click", runEnrichSandbox);
    document.querySelectorAll("[data-sb-enr]").forEach((chip) => {
      chip.addEventListener("click", () => {
        const [la, lo] = chip.dataset.sbEnr.split(",");
        enrLat.value = la;
        enrLon.value = lo;
        runEnrichSandbox();
      });
    });
  }

  // Sandbox C: Live mountGeoJSON Private Overlay + Relational nearby()
  const nbInput = document.getElementById("sb-nb-input");
  const nbBtn = document.getElementById("sb-nb-run");
  const nbMeta = document.getElementById("sb-nb-meta");
  const nbOut = document.getElementById("sb-nb-out");

  async function runNearbySandbox() {
    const q = nbInput.value.trim();
    if (!q) return;
    nbBtn.disabled = true;
    nbMeta.textContent = "Mounting 3 private GeoJSON sites in RAM & scanning S2 Hilbert cells…";
    try {
      const geo = await getClient();
      if (!demoOverlayMounted) {
        geo.mountGeoJSON("acme_demo", DEMO_OVERLAY_GEOJSON);
        demoOverlayMounted = true;
      }
      const res = await geo.nearby(q, { limit: 5 });
      nbMeta.textContent = `${res.count} hits · ${fmtStats(res)}`;
      nbOut.textContent = JSON.stringify(res, null, 2);
    } catch (err) {
      nbMeta.textContent = "Error";
      nbOut.textContent = String(err?.message || err);
    } finally {
      nbBtn.disabled = false;
    }
  }

  if (nbBtn) {
    nbBtn.addEventListener("click", runNearbySandbox);
    nbInput.addEventListener("keydown", (e) => e.key === "Enter" && runNearbySandbox());
    document.querySelectorAll("[data-sb-nb]").forEach((chip) => {
      chip.addEventListener("click", () => {
        nbInput.value = chip.dataset.sbNb;
        runNearbySandbox();
      });
    });
  }

  // Sandbox D: Zero-Network parseDirect() & encodeSpatial()
  const spInput = document.getElementById("sb-sp-input");
  const spBtn = document.getElementById("sb-sp-run");
  const spMeta = document.getElementById("sb-sp-meta");
  const spOut = document.getElementById("sb-sp-out");

  async function runSpatialSandbox() {
    const raw = spInput.value.trim();
    if (!raw) return;
    try {
      const t0 = performance.now();
      const parsed = await Texspace.parseDirect(raw);
      const encoded = parsed ? await Texspace.encodeSpatial(parsed.lat, parsed.lon) : null;
      const ms = (performance.now() - t0).toFixed(2);
      spMeta.textContent = `${ms} ms · 0 HTTP requests · pure-Rust WASM`;
      spOut.textContent = JSON.stringify({ parsed, encoded }, null, 2);
    } catch (err) {
      spMeta.textContent = "Error";
      spOut.textContent = String(err?.message || err);
    }
  }

  if (spBtn) {
    spBtn.addEventListener("click", runSpatialSandbox);
    spInput.addEventListener("keydown", (e) => e.key === "Enter" && runSpatialSandbox());
    document.querySelectorAll("[data-sb-sp]").forEach((chip) => {
      chip.addEventListener("click", () => {
        spInput.value = chip.dataset.sbSp;
        runSpatialSandbox();
      });
    });
  }
}

initCopyButtons();
initCodeTabs();
initSidebarSearch();
initScrollSpy();
initSandboxes();
