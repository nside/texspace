(() => {
  'use strict';

  const API_BASE = window.location.protocol === 'file:' ? 'https://api.texspace.dev' : '';

  function escapeHtml(s) {
    return String(s)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;');
  }

  function highlightJson(obj) {
    const raw = escapeHtml(JSON.stringify(obj, null, 2));
    return raw.replace(
      /("(\\u[a-zA-Z0-9]{4}|\\[^u]|[^\\"])*"(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d*)?(?:[eE][+\-]?\d+)?)/g,
      (m) => {
        if (/^"/.test(m)) {
          return /:$/.test(m)
            ? `<span class="jk">${m}</span>`
            : `<span class="js">${m}</span>`;
        }
        if (/true|false|null/.test(m)) return `<span class="jb">${m}</span>`;
        return `<span class="jn">${m}</span>`;
      }
    );
  }

  function wireCopyButtons() {
    document.querySelectorAll('[data-copy]').forEach((btn) => {
      btn.addEventListener('click', async () => {
        const target = btn.getAttribute('data-copy');
        const text = target.startsWith('#')
          ? (document.querySelector(target)?.textContent || '').trim().replace(/^\$\s*/, '')
          : target;
        try {
          await navigator.clipboard.writeText(text);
          const orig = btn.textContent;
          btn.textContent = 'Copied';
          btn.classList.add('copied');
          setTimeout(() => {
            btn.textContent = orig;
            btn.classList.remove('copied');
          }, 1400);
        } catch {
          // Clipboard blocked
        }
      });
    });
  }

  async function checkHealth() {
    const badge = document.getElementById('nav-health-text');
    if (!badge) return;
    try {
      const r = await fetch(`${API_BASE}/health`);
      if (!r.ok) return;
      const d = await r.json();
      if (d && d.shards) {
        badge.textContent = `v${d.version || '0.2.2'} · ${d.shards} shards`;
      }
    } catch {
      // Keep default badge
    }
  }

  // ---------------------------------------------------------------------------
  // Live API Playground (/v1/search, /v1/reverse, /v1/geoip, /v1/timezone)
  // ---------------------------------------------------------------------------
  const ENDPOINTS = {
    search: {
      placeholder: 'Address, intersection, Plus Code, or airport...',
      samples: [
        { label: '10 Downing St', val: '10 Downing Street, London' },
        { label: '4865 Mission St Apt 4B', val: '4865 Mission St Apt 4B, San Francisco, CA 94112' },
        { label: 'Jianguomenwai, Beijing', val: 'Jianguomenwai Dajie, Beijing' },
        { label: 'Plus Code', val: '849VCWC8+R9' },
      ],
      buildUrl: (v) => `/v1/search?text=${encodeURIComponent(v)}&format=compact&size=2`,
      demoUrl: (v) => `/demo?q=${encodeURIComponent(v)}`,
    },
    reverse: {
      placeholder: 'lat, lon (e.g. 51.5034, -0.1276)',
      samples: [
        { label: 'London', val: '51.5034, -0.1276' },
        { label: 'San Francisco', val: '37.72047, -122.43765' },
        { label: 'Sydney', val: '-33.8688, 151.2093' },
      ],
      buildUrl: (v) => {
        const [la, lo] = v.split(',').map((s) => s.trim());
        return `/v1/reverse?point.lat=${encodeURIComponent(la || '51.5034')}&point.lon=${encodeURIComponent(lo || '-0.1276')}&format=compact&size=2`;
      },
      demoUrl: () => '/demo',
    },
    geoip: {
      placeholder: 'IPv4 or IPv6 (leave empty for your IP)',
      samples: [
        { label: '8.8.8.8', val: '8.8.8.8' },
        { label: '1.1.1.1', val: '1.1.1.1' },
        { label: '204.168.198.23', val: '204.168.198.23' },
        { label: 'my IP', val: '' },
      ],
      buildUrl: (v) => (v.trim() ? `/v1/geoip?ip=${encodeURIComponent(v.trim())}` : '/v1/geoip'),
      demoUrl: () => '/demo',
    },
    timezone: {
      placeholder: 'lat, lon (e.g. 37.7749, -122.4194)',
      samples: [
        { label: 'San Francisco', val: '37.7749, -122.4194' },
        { label: 'Kathmandu (+05:45)', val: '27.7172, 85.3240' },
        { label: 'Sydney', val: '-33.8688, 151.2093' },
        { label: 'Pacific Ocean', val: '0.0, -150.0' },
      ],
      buildUrl: (v) => `/v1/timezone?location=${encodeURIComponent(v.replace(/\s+/g, ''))}`,
      demoUrl: () => '/demo',
    },
  };

  function initPlayground() {
    const input = document.getElementById('pg-input');
    const runBtn = document.getElementById('pg-run');
    const samplesEl = document.getElementById('pg-samples');
    const urlEl = document.getElementById('pg-url');
    const statusEl = document.getElementById('pg-status');
    const outEl = document.getElementById('pg-output');
    const openDemo = document.getElementById('pg-open-demo');
    if (!input || !outEl) return;

    let currentEp = 'search';
    let controller = null;

    function renderSamples() {
      const ep = ENDPOINTS[currentEp];
      input.placeholder = ep.placeholder;
      samplesEl.innerHTML = '';
      ep.samples.forEach((s, idx) => {
        const b = document.createElement('button');
        b.className = 'pg-chip' + (idx === 0 ? ' active' : '');
        b.textContent = s.label;
        b.addEventListener('click', () => {
          samplesEl.querySelectorAll('.pg-chip').forEach((c) => c.classList.remove('active'));
          b.classList.add('active');
          input.value = s.val;
          runQuery();
        });
        samplesEl.appendChild(b);
      });
    }

    async function runQuery() {
      const ep = ENDPOINTS[currentEp];
      const val = input.value;
      const path = ep.buildUrl(val);
      urlEl.textContent = `GET ${path}`;
      if (openDemo) openDemo.href = ep.demoUrl(val);
      statusEl.textContent = 'fetching...';

      if (controller) controller.abort();
      controller = new AbortController();
      const t0 = performance.now();
      try {
        const resp = await fetch(`${API_BASE}${path}`, { signal: controller.signal });
        const dt = Math.round(performance.now() - t0);
        const data = await resp.json();
        statusEl.textContent = `${resp.status} · ${dt} ms`;
        outEl.innerHTML = highlightJson(data);
      } catch (err) {
        if (err && err.name === 'AbortError') return;
        statusEl.textContent = 'offline';
        outEl.textContent = `Request failed (${err?.message || 'network error'}). Try running locally with:\n  texspace serve --db data/global --port 4000`;
      }
    }

    document.querySelectorAll('.pg-tab').forEach((tab) => {
      tab.addEventListener('click', () => {
        document.querySelectorAll('.pg-tab').forEach((t) => {
          t.classList.remove('active');
          t.setAttribute('aria-selected', 'false');
        });
        tab.classList.add('active');
        tab.setAttribute('aria-selected', 'true');
        currentEp = tab.getAttribute('data-ep') || 'search';
        renderSamples();
        input.value = ENDPOINTS[currentEp].samples[0].val;
        runQuery();
      });
    });

    runBtn.addEventListener('click', runQuery);
    input.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') runQuery();
    });

    renderSamples();
    runQuery();
  }

  // ---------------------------------------------------------------------------
  // Interactive Equal Earth 128-Shard Atlas
  // ---------------------------------------------------------------------------
  function initPlanetaryAtlas() {
    const canvas = document.getElementById('atlas-canvas');
    if (!canvas || !window.TEXSPACE_SHARDS || !window.WORLD_CITY_DOTS) return;
    const ctx = canvas.getContext('2d');
    const W = canvas.width;
    const H = canvas.height;
    const CX = W / 2;
    const CY = H / 2 + 4;
    const SCALE = 192;

    const A1 = 1.340264;
    const A2 = -0.081106;
    const A3 = 0.000893;
    const A4 = 0.003796;
    const M = Math.sqrt(3) / 2;

    function project(lonDeg, latDeg) {
      const lam = (lonDeg * Math.PI) / 180;
      const phi = (latDeg * Math.PI) / 180;
      const theta = Math.asin(Math.max(-1, Math.min(1, M * Math.sin(phi))));
      const t2 = theta * theta;
      const t6 = t2 * t2 * t2;
      const x = (2 * Math.sqrt(3) * lam * Math.cos(theta)) /
        (3 * (9 * A4 * t6 * t2 + 7 * A3 * t6 + 3 * A2 * t2 + A1));
      const y = theta * (A1 + A2 * t2 + t6 * (A3 + A4 * t2));
      return [CX + x * SCALE, CY - y * SCALE];
    }

    const shards = window.TEXSPACE_SHARDS;
    const dots = window.WORLD_CITY_DOTS;
    const tooltip = document.getElementById('atlas-tooltip');
    const cmdText = document.getElementById('atlas-cmd-text');
    const statCount = document.getElementById('atlas-stat-count');
    const statEntities = document.getElementById('atlas-stat-entities');
    const statSize = document.getElementById('atlas-stat-size');

    const EU_PREFIXES = ['gb_', 'de_', 'fr_', 'nl_', 'be_', 'ch_', 'at_', 'es_', 'it_', 'pl_', 'se_', 'dk_', 'ie_', 'cz_', 'eu_'];
    const APAC_PREFIXES = ['jp_', 'au_', 'kr_', 'tw_', 'sg_', 'nz_', 'in_', 'cn_', 'sea_', 'oceania_'];

    function matchPreset(shard, preset) {
      if (preset === 'planet') return true;
      if (preset === 'us') return shard.id.startsWith('us_');
      if (preset === 'eu') return EU_PREFIXES.some((p) => shard.id.startsWith(p));
      if (preset === 'apac') return APAC_PREFIXES.some((p) => shard.id.startsWith(p));
      if (preset === 'gb') return shard.id.startsWith('gb_') || shard.id === 'ie_ie';
      return shard.id === preset;
    }

    let activePreset = 'planet';
    let hoveredShard = null;
    let selectedShard = null;

    const projectedShards = shards.map((s) => {
      const [minLat, minLon, maxLat, maxLon] = s.bbox;
      const lo0 = Math.max(-179.5, Math.min(179.5, minLon));
      const lo1 = Math.max(-179.5, Math.min(179.5, maxLon));
      const pts = [];
      const steps = 6;
      for (let i = 0; i <= steps; i++) pts.push(project(lo0 + (lo1 - lo0) * (i / steps), maxLat));
      for (let i = 1; i <= steps; i++) pts.push(project(lo1, maxLat - (maxLat - minLat) * (i / steps)));
      for (let i = 1; i <= steps; i++) pts.push(project(lo1 - (lo1 - lo0) * (i / steps), minLat));
      for (let i = 1; i < steps; i++) pts.push(project(lo0, minLat + (maxLat - minLat) * (i / steps)));
      let x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9;
      pts.forEach(([px, py]) => {
        if (px < x0) x0 = px; if (px > x1) x1 = px;
        if (py < y0) y0 = py; if (py > y1) y1 = py;
      });
      return { ...s, pts, area: (x1 - x0) * (y1 - y0), x0, y0, x1, y1 };
    });

    function pointInPoly(px, py, pts) {
      let inside = false;
      for (let i = 0, j = pts.length - 1; i < pts.length; j = i++) {
        const [xi, yi] = pts[i], [xj, yj] = pts[j];
        const hit = ((yi > py) !== (yj > py)) &&
          (px < ((xj - xi) * (py - yi)) / ((yj - yi) || 1e-9) + xi);
        if (hit) inside = !inside;
      }
      return inside;
    }

    function updateSummary() {
      const list = selectedShard
        ? [selectedShard]
        : projectedShards.filter((s) => matchPreset(s, activePreset));
      const totalEnt = list.reduce((a, s) => a + (s.entities || 0), 0);
      const rawGb = list.reduce((a, s) => a + (s.core_mb || 0) + (s.bldg_mb || 0), 0) / 1000;
      const routerExtra = (!selectedShard && activePreset === 'planet') ? 0.6 : 0;
      const compGb = rawGb / 3.06 + routerExtra;
      const target = selectedShard ? selectedShard.id : activePreset;
      const withBldg = list.some((s) => s.bldg_mb > 0);
      if (cmdText) {
        cmdText.innerHTML = `<span class="prompt">$</span> texspace pull <strong>${escapeHtml(target)}</strong>${withBldg ? ' --with-buildings' : ''} --out ./texspace-data`;
      }
      if (statCount) statCount.textContent = `${list.length} shard${list.length === 1 ? '' : 's'}`;
      if (statEntities) statEntities.textContent = `${(totalEnt / 1e6).toFixed(1)}M entities`;
      if (statSize) statSize.textContent = compGb >= 1 ? `~${compGb.toFixed(1)} GB zstd` : `~${Math.max(12, Math.round(compGb * 1000))} MB zstd`;
    }

    function render() {
      ctx.clearRect(0, 0, W, H);
      ctx.beginPath();
      for (let lat = -90; lat <= 90; lat += 3) {
        const [x, y] = project(-180, lat);
        if (lat === -90) ctx.moveTo(x, y); else ctx.lineTo(x, y);
      }
      for (let lat = 90; lat >= -90; lat -= 3) {
        const [x, y] = project(180, lat);
        ctx.lineTo(x, y);
      }
      ctx.closePath();
      ctx.fillStyle = '#0a0f17';
      ctx.fill();
      ctx.strokeStyle = 'rgba(148, 163, 184, 0.25)';
      ctx.lineWidth = 1;
      ctx.stroke();

      ctx.save();
      ctx.clip();

      ctx.lineWidth = 0.6;
      for (let lon = -150; lon <= 150; lon += 30) {
        ctx.beginPath();
        for (let lat = -90; lat <= 90; lat += 5) {
          const [x, y] = project(lon, lat);
          if (lat === -90) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
        ctx.strokeStyle = 'rgba(148, 163, 184, 0.08)';
        ctx.stroke();
      }
      [-60, -30, 0, 30, 60].forEach((lat) => {
        ctx.beginPath();
        for (let lon = -180; lon <= 180; lon += 6) {
          const [x, y] = project(lon, lat);
          if (lon === -180) ctx.moveTo(x, y); else ctx.lineTo(x, y);
        }
        ctx.strokeStyle = lat === 0 ? 'rgba(148, 163, 184, 0.18)' : 'rgba(148, 163, 184, 0.08)';
        ctx.stroke();
      });

      for (let i = 0; i < dots.length; i += 3) {
        const [x, y] = project(dots[i] / 10, dots[i + 1] / 10);
        const tier = dots[i + 2];
        ctx.fillStyle = tier >= 3
          ? 'rgba(226, 232, 240, 0.72)'
          : tier === 2 ? 'rgba(148, 163, 184, 0.48)' : 'rgba(148, 163, 184, 0.24)';
        const sz = tier >= 3 ? 2 : 1.3;
        ctx.fillRect(x - sz / 2, y - sz / 2, sz, sz);
      }

      const sorted = [...projectedShards].sort((a, b) => b.area - a.area);
      sorted.forEach((s) => {
        const isPreset = selectedShard ? (selectedShard.id === s.id) : matchPreset(s, activePreset);
        const isHover = hoveredShard && hoveredShard.id === s.id;
        ctx.beginPath();
        s.pts.forEach(([px, py], i) => {
          if (i === 0) ctx.moveTo(px, py); else ctx.lineTo(px, py);
        });
        ctx.closePath();

        if (isHover) {
          ctx.fillStyle = 'rgba(52, 211, 153, 0.30)';
          ctx.strokeStyle = '#34d399';
          ctx.lineWidth = 1.6;
        } else if (isPreset) {
          ctx.fillStyle = activePreset === 'planet' && !selectedShard
            ? 'rgba(52, 211, 153, 0.06)'
            : 'rgba(52, 211, 153, 0.18)';
          ctx.strokeStyle = activePreset === 'planet' && !selectedShard
            ? 'rgba(52, 211, 153, 0.32)'
            : 'rgba(52, 211, 153, 0.85)';
          ctx.lineWidth = activePreset === 'planet' && !selectedShard ? 0.75 : 1.25;
        } else {
          ctx.fillStyle = 'rgba(148, 163, 184, 0.015)';
          ctx.strokeStyle = 'rgba(148, 163, 184, 0.12)';
          ctx.lineWidth = 0.5;
        }
        ctx.fill();
        ctx.stroke();
      });

      ctx.restore();
    }

    function hitTest(clientX, clientY) {
      const rect = canvas.getBoundingClientRect();
      const x = ((clientX - rect.left) / rect.width) * W;
      const y = ((clientY - rect.top) / rect.height) * H;
      let best = null;
      for (const s of projectedShards) {
        if (x < s.x0 || x > s.x1 || y < s.y0 || y > s.y1) continue;
        if (pointInPoly(x, y, s.pts) && (!best || s.area < best.area)) {
          best = s;
        }
      }
      return { best, relX: clientX - rect.left, relY: clientY - rect.top, rectW: rect.width };
    }

    canvas.addEventListener('mousemove', (e) => {
      const { best, relX, relY, rectW } = hitTest(e.clientX, e.clientY);
      if (best !== hoveredShard) {
        hoveredShard = best;
        render();
      }
      if (best && tooltip) {
        const compMb = Math.round((best.core_mb + best.bldg_mb) / 3.06);
        tooltip.style.display = 'block';
        tooltip.style.left = `${Math.min(rectW - 245, Math.max(10, relX + 12))}px`;
        tooltip.style.top = `${Math.max(10, relY - 10)}px`;
        tooltip.innerHTML = `
          <div style="color:#34d399;font-weight:600;margin-bottom:2px;">${escapeHtml(best.id)} &middot; ${escapeHtml(best.name)}</div>
          <div>${best.entities.toLocaleString()} entities &middot; ~${compMb} MB zstd</div>
          <div style="color:#94a3b8;font-size:10.5px;">click to select</div>
        `;
      } else if (tooltip) {
        tooltip.style.display = 'none';
      }
    });

    canvas.addEventListener('mouseleave', () => {
      hoveredShard = null;
      if (tooltip) tooltip.style.display = 'none';
      render();
    });

    canvas.addEventListener('click', (e) => {
      const { best } = hitTest(e.clientX, e.clientY);
      if (best) {
        selectedShard = (selectedShard && selectedShard.id === best.id) ? null : best;
        document.querySelectorAll('.preset-pill').forEach((p) => p.classList.remove('active'));
        if (!selectedShard) {
          document.querySelector(`.preset-pill[data-preset="${activePreset}"]`)?.classList.add('active');
        }
        updateSummary();
        render();
      }
    });

    document.querySelectorAll('.preset-pill').forEach((pill) => {
      pill.addEventListener('click', () => {
        document.querySelectorAll('.preset-pill').forEach((p) => p.classList.remove('active'));
        pill.classList.add('active');
        activePreset = pill.getAttribute('data-preset') || 'planet';
        selectedShard = null;
        updateSummary();
        render();
      });
    });

    updateSummary();
    render();
  }

  function initCodeTabs() {
    document.querySelectorAll('.code-shell').forEach((shell) => {
      const tabs = shell.querySelectorAll('.code-tab');
      const panes = shell.querySelectorAll('.code-pane');
      tabs.forEach((tab) => {
        tab.addEventListener('click', () => {
          const id = tab.getAttribute('data-tab');
          tabs.forEach((t) => t.classList.remove('active'));
          panes.forEach((p) => p.classList.remove('active'));
          tab.classList.add('active');
          shell.querySelector(`#pane-${id}`)?.classList.add('active');
        });
      });
    });
  }

  document.addEventListener('DOMContentLoaded', () => {
    wireCopyButtons();
    checkHealth();
    initPlayground();
    initPlanetaryAtlas();
    initCodeTabs();
  });
})();
