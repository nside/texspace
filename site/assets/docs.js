import { Texspace } from "/sdk/index.js?v=45";

const TXG_URL = "https://shards.texspace.dev/txg/v4";

let clientPromise = null;
let demoOverlayMounted = false;
let searchIndexCache = null;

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

function escapeHtml(str) {
  return String(str)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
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

// 3. Mobile sidebar drawer
function initMobileDrawer() {
  const btn = document.getElementById("docs-mobile-toggle");
  const sidebar = document.getElementById("docs-sidebar");
  const backdrop = document.getElementById("docs-drawer-backdrop");
  if (!btn || !sidebar || !backdrop) return;

  const setOpen = (open) => {
    sidebar.classList.toggle("open", open);
    backdrop.hidden = !open;
    btn.setAttribute("aria-expanded", open ? "true" : "false");
  };

  btn.addEventListener("click", () => setOpen(!sidebar.classList.contains("open")));
  backdrop.addEventListener("click", () => setOpen(false));
  sidebar.querySelectorAll("a").forEach((a) => a.addEventListener("click", () => setOpen(false)));
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && sidebar.classList.contains("open")) {
      setOpen(false);
    }
  });
}

// 4. Right "On This Page" TOC scrollspy
function initTocScrollSpy() {
  const tocLinks = [...document.querySelectorAll("#docs-toc a[href^='#']")];
  if (!tocLinks.length) return;

  const targets = tocLinks
    .map((a) => ({
      link: a,
      el: document.getElementById(a.getAttribute("href").slice(1)),
    }))
    .filter((t) => t.el);

  if (!targets.length) return;

  const setActive = (id) => {
    tocLinks.forEach((a) => a.classList.toggle("active", a.getAttribute("href") === `#${id}`));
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
    { rootMargin: "-76px 0px -70% 0px", threshold: 0.01 }
  );

  targets.forEach((t) => obs.observe(t.el));
}

// 5. Cross-page Cmd/Ctrl+K Search Modal
function initSearchModal() {
  const modal = document.getElementById("docs-search-modal");
  const input = document.getElementById("docs-modal-input");
  const resultsEl = document.getElementById("docs-modal-results");
  const triggers = [...document.querySelectorAll("[data-open-docs-search]")];
  if (!modal || !input || !resultsEl) return;

  const indexUrl = document.body.dataset.searchIndex || "/assets/docs-search-index.json";
  let items = [];
  let selectedIdx = 0;

  async function loadIndex() {
    if (searchIndexCache) return searchIndexCache;
    const res = await fetch(indexUrl);
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    searchIndexCache = await res.json();
    return searchIndexCache;
  }

  function highlight(text, tokens) {
    let out = escapeHtml(text);
    for (const tok of tokens) {
      if (tok.length < 2) continue;
      const re = new RegExp(`(${tok.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")})`, "gi");
      out = out.replace(re, "<mark>$1</mark>");
    }
    return out;
  }

  function scoreRecord(rec, qLower, tokens) {
    const title = (rec.title || "").toLowerCase();
    const page = (rec.pageTitle || "").toLowerCase();
    const group = (rec.group || "").toLowerCase();
    const text = (rec.text || "").toLowerCase();
    const isPageRoot = !rec.url.includes("#");

    let score = 0;
    if (title === qLower) score += 120;
    else if (title.startsWith(qLower)) score += 75;
    else if (title.includes(qLower)) score += 50;

    if (page.includes(qLower)) score += 22;
    if (text.includes(qLower)) score += 18;

    for (const t of tokens) {
      let matched = false;
      if (title.includes(t)) {
        score += 24;
        matched = true;
      }
      if (page.includes(t)) {
        score += 10;
        matched = true;
      }
      if (group.includes(t)) {
        score += 6;
        matched = true;
      }
      if (text.includes(t)) {
        score += 8;
        matched = true;
      }
      if (!matched) return 0;
    }

    if (isPageRoot) score += 12;
    return score;
  }

  function renderResults(query) {
    const q = query.trim().toLowerCase();
    const tokens = q.split(/\s+/).filter(Boolean);

    let ranked;
    if (!q) {
      // Show top page-level cards when search box is empty
      ranked = items.filter((r) => !r.url.includes("#")).slice(0, 10);
    } else {
      ranked = items
        .map((rec) => ({ rec, s: scoreRecord(rec, q, tokens) }))
        .filter((x) => x.s > 0)
        .sort((a, b) => b.s - a.s)
        .slice(0, 14)
        .map((x) => x.rec);
    }

    selectedIdx = 0;

    if (!ranked.length) {
      resultsEl.innerHTML = `<div class="docs-modal-empty">No matching docs for &ldquo;${escapeHtml(query)}&rdquo;.</div>`;
      return;
    }

    resultsEl.innerHTML = ranked
      .map((rec, i) => {
        const sub = rec.url.includes("#")
          ? `<div class="docs-modal-item-page">${escapeHtml(rec.pageTitle)}</div>`
          : "";
        const snippet = rec.text
          ? `<div class="docs-modal-item-snippet">${highlight(rec.text, tokens)}</div>`
          : "";
        return `<a class="docs-modal-item${i === 0 ? " selected" : ""}" href="${escapeHtml(rec.url)}" data-idx="${i}">
          <div class="docs-modal-item-top">
            <span class="docs-modal-item-title">${highlight(rec.title, tokens)}</span>
            <span class="docs-modal-item-group">${escapeHtml(rec.group)}</span>
          </div>
          ${sub}
          ${snippet}
        </a>`;
      })
      .join("");
  }

  function updateSelection(nextIdx) {
    const links = [...resultsEl.querySelectorAll(".docs-modal-item")];
    if (!links.length) return;
    selectedIdx = ((nextIdx % links.length) + links.length) % links.length;
    links.forEach((el, i) => el.classList.toggle("selected", i === selectedIdx));
    links[selectedIdx].scrollIntoView({ block: "nearest" });
  }

  async function openModal() {
    modal.hidden = false;
    input.value = "";
    input.focus();
    if (!items.length) {
      resultsEl.innerHTML = '<div class="docs-modal-empty">Loading search index&hellip;</div>';
      try {
        items = await loadIndex();
      } catch (err) {
        resultsEl.innerHTML = `<div class="docs-modal-empty">Failed to load search index (${escapeHtml(err.message)}).</div>`;
        return;
      }
    }
    renderResults("");
  }

  function closeModal() {
    modal.hidden = true;
  }

  triggers.forEach((btn) => btn.addEventListener("click", openModal));
  modal.addEventListener("click", (e) => {
    if (e.target === modal) closeModal();
  });
  resultsEl.addEventListener("click", (e) => {
    if (e.target.closest(".docs-modal-item")) closeModal();
  });

  input.addEventListener("input", () => renderResults(input.value));
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      updateSelection(selectedIdx + 1);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      updateSelection(selectedIdx - 1);
    } else if (e.key === "Enter") {
      const sel = resultsEl.querySelector(".docs-modal-item.selected");
      if (sel) {
        e.preventDefault();
        window.location.href = sel.getAttribute("href");
        closeModal();
      }
    } else if (e.key === "Escape") {
      e.preventDefault();
      closeModal();
    }
  });

  document.addEventListener("keydown", (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      if (modal.hidden) openModal();
      else closeModal();
    } else if (
      e.key === "/" &&
      modal.hidden &&
      !e.metaKey &&
      !e.ctrlKey &&
      !e.altKey &&
      !/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement?.tagName || "") &&
      !document.activeElement?.shadowRoot
    ) {
      e.preventDefault();
      openModal();
    } else if (e.key === "Escape" && !modal.hidden) {
      closeModal();
    }
  });
}

// 6. Tailored Live Interactive Sandboxes (only hydrates what exists on the current page)
async function initSandboxes() {
  // Sandbox 1: Live Checkout Form (<texspace-address-input verify>)
  const checkoutBox = document.getElementById("sb-checkout");
  if (checkoutBox) {
    const metaEl = document.getElementById("sb-checkout-meta");
    const outEl = document.getElementById("sb-checkout-out");
    const inputEl = document.getElementById("sb-checkout-input");
    try {
      await import("/sdk/element.js?v=45");
      const syncTheme = () => {
        const t = document.documentElement.getAttribute("data-theme") || "dark";
        if (inputEl) inputEl.setAttribute("theme", t);
      };
      syncTheme();
      window.addEventListener("texspace:themechange", syncTheme);

      inputEl?.addEventListener("texspace:select", (e) => {
        const d = e.detail || {};
        metaEl.textContent = `${d.deliverable ? "Deliverable" : "Check address"} · ${d.status || d.matchLevel || "matched"}${d.conflictingTokens?.length ? ` · conflicts: ${d.conflictingTokens.join(", ")}` : ""}`;
        outEl.textContent = JSON.stringify(d, null, 2);
      });

      checkoutBox.querySelectorAll("[data-sb-checkout]").forEach((chip) => {
        chip.addEventListener("click", async () => {
          const sample = chip.dataset.sbCheckout;
          if (!inputEl || !sample) return;
          metaEl.textContent = `Verifying "${sample}"…`;
          const form = document.getElementById("sb-checkout-form");
          if (form) {
            form.querySelectorAll("input").forEach((el) => {
              el.value = "";
            });
          }
          try {
            await inputEl.query(sample, { selectFirst: true });
          } catch (err) {
            metaEl.textContent = "Error";
            outEl.textContent = String(err?.message || err);
          }
        });
      });
    } catch (err) {
      metaEl.textContent = `Could not load element SDK: ${err?.message || err}`;
    }
  }

  // Sandbox 2: Fuzzy Search & Verification
  const searchInput = document.getElementById("sb-search-input");
  const searchMode = document.getElementById("sb-search-mode");
  const searchBtn = document.getElementById("sb-search-run");
  const searchMeta = document.getElementById("sb-search-meta");
  const searchOut = document.getElementById("sb-search-out");

  let searchFocus = null;
  let searchFocusQuery = "";

  function parseFocusPair(raw) {
    if (!raw) return null;
    const parts = raw.split(",").map((s) => Number(s.trim()));
    return parts.length === 2 && Number.isFinite(parts[0]) && Number.isFinite(parts[1]) ? parts : null;
  }

  async function runSearchSandbox() {
    const q = searchInput.value.trim();
    if (!q) return;
    const mode = searchMode.value;
    const focus =
      searchFocus && q.toLowerCase() === searchFocusQuery.toLowerCase()
        ? searchFocus
        : mode === "autocomplete" && q.toLowerCase().startsWith("2750 mid")
          ? [37.4419, -122.1430]
          : null;
    searchBtn.disabled = true;
    searchMeta.textContent = "Searching…";
    try {
      const geo = await getClient();
      const res =
        mode === "verify"
          ? await geo.verify(q)
          : mode === "autocomplete"
            ? await geo.autocomplete(q, { limit: 4, ...(focus ? { focus } : {}) })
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
    searchInput.addEventListener("input", () => {
      if (searchInput.value.trim().toLowerCase() !== searchFocusQuery.toLowerCase()) {
        searchFocus = null;
        searchFocusQuery = "";
      }
    });
    searchInput.addEventListener("keydown", (e) => e.key === "Enter" && runSearchSandbox());
    document.querySelectorAll("[data-sb-search]").forEach((chip) => {
      chip.addEventListener("click", () => {
        searchInput.value = chip.dataset.sbSearch;
        if (chip.dataset.sbMode) searchMode.value = chip.dataset.sbMode;
        searchFocus = parseFocusPair(chip.dataset.sbFocus);
        searchFocusQuery = searchFocus ? chip.dataset.sbSearch.trim() : "";
        runSearchSandbox();
      });
    });
  }

  // Sandbox 3: Territory & Data Enrichment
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
    enrMeta.textContent = "Enriching address, timezone, state & country…";
    try {
      const geo = await getClient();
      const res = await geo.enrich(lat, lon, {
        reverse: true,
        timezone: true,
        spatial: false,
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

  // Sandbox 4: Private Overlays + Relational Nearby
  const nbInput = document.getElementById("sb-nb-input");
  const nbBtn = document.getElementById("sb-nb-run");
  const nbMeta = document.getElementById("sb-nb-meta");
  const nbOut = document.getElementById("sb-nb-out");

  async function runNearbySandbox() {
    const q = nbInput.value.trim();
    if (!q) return;
    nbBtn.disabled = true;
    nbMeta.textContent = "Searching nearby private sites & public places…";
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

  // Sandbox 5: Zero-Network Spatial Grid Converter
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

  // Non-blocking idle + hover pre-warming for any interactive TXG sandbox present on this docs page
  const warmItems = [];
  if (checkoutBox) {
    checkoutBox.querySelectorAll("[data-sb-checkout]").forEach((chip) => {
      const q = chip.dataset.sbCheckout;
      if (!q) return;
      const item = { type: "verify", query: q };
      warmItems.push(item);
      const trigger = () => getClient().then((g) => g.warm([item], { respectSaveData: false, delayMs: 0 })).catch(() => {});
      chip.addEventListener("pointerenter", trigger);
      chip.addEventListener("focus", trigger);
    });
  }
  if (searchBtn) {
    document.querySelectorAll("[data-sb-search]").forEach((chip) => {
      const q = chip.dataset.sbSearch;
      const mode = chip.dataset.sbMode || "search";
      if (!q) return;
      const item = { type: mode === "verify" ? "verify" : mode === "autocomplete" ? "autocomplete" : "search", query: q, limit: mode === "autocomplete" ? 4 : 3 };
      warmItems.push(item);
      const trigger = () => getClient().then((g) => g.warm([item], { respectSaveData: false, delayMs: 0 })).catch(() => {});
      chip.addEventListener("pointerenter", trigger);
      chip.addEventListener("focus", trigger);
    });
  }
  if (enrBtn) {
    document.querySelectorAll("[data-sb-enr]").forEach((chip) => {
      const [la, lo] = String(chip.dataset.sbEnr || "").split(",").map(Number);
      if (!Number.isFinite(la) || !Number.isFinite(lo)) return;
      const item = { type: "enrich", lat: la, lon: lo, reverse: true, timezone: true, spatial: false, layers: ["layers/us_states.txg", "layers/world_countries.txg"] };
      warmItems.push(item);
      const trigger = () => getClient().then((g) => g.warm([item], { respectSaveData: false, delayMs: 0 })).catch(() => {});
      chip.addEventListener("pointerenter", trigger);
      chip.addEventListener("focus", trigger);
    });
  }
  if (nbBtn) {
    document.querySelectorAll("[data-sb-nb]").forEach((chip) => {
      const q = chip.dataset.sbNb;
      if (!q) return;
      const item = { type: "nearby", query: q, limit: 5, include_planet: true, include_overlays: true };
      warmItems.push(item);
      const trigger = () => getClient().then((g) => g.warm([item], { respectSaveData: false, delayMs: 0 })).catch(() => {});
      chip.addEventListener("pointerenter", trigger);
      chip.addEventListener("focus", trigger);
    });
  }
  if (warmItems.length > 0) {
    const startWarm = () => getClient().then((g) => g.warm(warmItems, { respectSaveData: true, delayMs: 100 })).catch(() => {});
    if (typeof window.requestIdleCallback === "function") {
      window.requestIdleCallback(startWarm, { timeout: 1800 });
    } else {
      setTimeout(startWarm, 600);
    }
  }
}

initCopyButtons();
initCodeTabs();
initMobileDrawer();
initTocScrollSpy();
initSearchModal();
initSandboxes();
