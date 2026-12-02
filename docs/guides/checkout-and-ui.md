# Checkout Autocomplete, React & MapLibre UI Guide

Replace Google Places Autocomplete ($2.83–$17/1,000 sessions) with zero-dependency, privacy-preserving serverless UI components. Customer addresses stay in the browser — only anonymous compressed byte ranges are fetched from static CDN files.

---

## 1. `<texspace-address-input>` Web Component (`texspace/element`)

Works natively in plain HTML, React, Vue, Svelte, Astro, Shopify, Webflow, Rails, and Django. Built with Shadow DOM, `formAssociated` form integration, WAI-ARIA combobox keyboard navigation (`ArrowDown`/`ArrowUp`/`Enter`/`Escape`), Light/Dark/Auto themes, and automatic GeoIP proximity focus.

### Minimal Checkout Form

```html
<script type="module" src="https://cdn.jsdelivr.net/npm/texspace/element.js"></script>

<form>
  <texspace-address-input
    name="address1"
    verify
    placeholder="Start typing your address..."
  ></texspace-address-input>

  <input name="address2" autocomplete="address-line2" placeholder="Apt / Suite" />
  <input name="city" autocomplete="address-level2" placeholder="City" />
  <input name="state" autocomplete="address-level1" placeholder="State / Region" />
  <input name="zip" autocomplete="postal-code" placeholder="Postal code" />
  <input name="country" autocomplete="country-name" placeholder="Country" />
</form>
```

### HTML Attributes & JS Properties

| Attribute | JS Property | Default | Description |
|---|---|---|---|
| `src` | `el.src` | `"https://shards.texspace.dev/txg/v2"` | Base TXG v2 archive URL or single `.txg` shard URL. |
| `value` | `el.value` | `""` | Input text value (synced with `ElementInternals` for native `<form>` submission). |
| `placeholder` | `el.placeholder` | `"Start typing an address..."` | Placeholder string. |
| `name` | `el.name` | `""` | Form field name submitted with enclosing `<form>`. |
| `theme` | `el.theme` | `"auto"` | `"auto"` (follows `prefers-color-scheme`), `"light"`, or `"dark"`. |
| `limit` | `el.limit` | `5` | Maximum dropdown suggestions. |
| `debounce` | `el.debounceMs` | `120` | Typing debounce delay in milliseconds. |
| `min-length` | `el.minLength` | `2` | Minimum characters before querying. |
| `focus` | — | `null` | Explicit `"lat,lon"` proximity bias (overrides automatic GeoIP focus). |
| `geoip` | `el.geoip` | `"auto"` | `"auto"` queries `https://api.texspace.dev/v1/geoip` once per session to bias results to the visitor's city & prefetch their local shard. Pass a custom GeoIP URL, or `"off"` to disable. |
| `autofill` | `el.autofill` | `"true"` | Automatically populates sibling form fields on selection (`"false"` to disable). |
| `verify` | `el.verify` | `false` | Boolean attribute. Runs `geo.verify()` on selection for deliverability grading, APN, `formattedLines`, `corrections`, and `conflictingTokens`. |
| `show-stats` | `el.showStats` | `"true"` | Shows compact HTTP 206 RTT/KB footer inside the dropdown (`"false"` to hide). |
| `prefetch` | `el.prefetch` | `"true"` | Pre-warms `router.txg` + local shard on mount/focus (`"false"` to disable). |
| `disabled` | `el.disabled` | `false` | Disables input interaction. |
| `required` | `el.required` | `false` | Marks input required for native HTML form validation. |
| — | `el.client` | `null` | Pass an existing shared `Texspace` instance or `Promise<Texspace>` to share one block cache across multiple inputs or a map. |
| — | `el.openOptions` | `{}` | Forwarded to `Texspace.open()` (e.g. `{ overlays: [...], headers: {...} }`). |

### Automatic `<form>` Field Mapping

When `autofill` is enabled, `autofillFormFields()` populates sibling `<input>` and `<select>` controls inside the enclosing `<form>` (dispatching both `input` and `change` events so React/Vue/Alpine/HTMX bindings update cleanly) using either standard HTML `autocomplete` tokens (including `shipping`/`billing` prefixes) or explicit `data-texspace` attributes:

| Field | `autocomplete` token(s) | `data-texspace` attribute |
|---|---|---|
| Street address | `address-line1`, `street-address` | `address-line1` |
| Unit / Apt / Suite | `address-line2` | `address-line2`, `unit` |
| City / Locality | `address-level2` | `city`, `locality` |
| State / Region | `address-level1` | `region`, `state` |
| Postal / ZIP code | `postal-code` | `postcode`, `zip` |
| Country | `country-name`, `country` | `country` |
| Latitude / Longitude | — | `lat`, `lon` |
| Parcel APN | — | `apn` |

### DOM Custom Events

| Event | `event.detail` | When fired |
|---|---|---|
| `texspace:select` | `TexspaceAddressDetail` | User picks a dropdown suggestion or presses Enter. |
| `texspace:results` | `TxgSearchResponse` | Autocomplete or search suggestions arrive. |
| `texspace:geoip` | `GeoipFocus` | Automatic origin-IP focus resolves (`{ lat, lon, city, region, countryCode, label }`). |
| `texspace:clear` | `null` | User clicks the clear button or calls `el.clear()`. |
| `texspace:error` | `Error` | A Range fetch fails. |

### Styling & CSS Custom Properties

Override any token directly on `texspace-address-input` in your stylesheet:

```css
texspace-address-input {
  --tx-bg: #ffffff;
  --tx-surface: #f8fafc;
  --tx-border: #d0d7de;
  --tx-border-focus: #2563eb;
  --tx-text: #0f172a;
  --tx-muted: #64748b;
  --tx-accent: #2563eb;
  --tx-radius: 8px;
  --tx-font: "Inter", system-ui, sans-serif;
}
```

---

## 2. React / Next.js (`texspace/react`)

SSR-safe (works in Next.js App Router, Pages Router, Remix, and Astro without `window is not defined` errors).

### `<TexspaceAddressInput />` Component

```tsx
"use client";

import { useState } from "react";
import { TexspaceAddressInput, type TexspaceAddressDetail } from "texspace/react";

export function ShippingCheckout() {
  const [selected, setSelected] = useState<TexspaceAddressDetail | null>(null);

  return (
    <form className="space-y-3">
      <TexspaceAddressInput
        verify
        geoip={true}
        theme="auto"
        placeholder="Enter shipping address..."
        onSelect={(detail) => setSelected(detail)}
        onGeoip={(loc) => console.log("Proximity focus:", loc.city)}
      />

      <input name="apt" autoComplete="shipping address-line2" placeholder="Apt / Suite" />
      <input name="city" autoComplete="shipping address-level2" placeholder="City" />
      <input name="state" autoComplete="shipping address-level1" placeholder="State" />
      <input name="zip" autoComplete="shipping postal-code" placeholder="Postal code" />
      <input name="country" autoComplete="shipping country-name" placeholder="Country" />

      {selected && (
        <p>
          {selected.deliverable ? "Deliverable" : "Check address"} — {selected.label}
          {selected.apn ? ` (APN ${selected.apn})` : ""}
        </p>
      )}
    </form>
  );
}
```

### `useTexspace()` Hook

Programmatic access to every serverless `Texspace` method with automatic lazy initialization and router prefetching:

```tsx
import { useTexspace } from "texspace/react";

export function StoreLocator() {
  const { ready, search, enrich, nearby, mountGeoJSON } = useTexspace(
    "https://shards.texspace.dev/txg/v2",
    { prefetchFocus: [37.7749, -122.4194] }
  );

  async function findNearest(address: string) {
    const res = await nearby(`stations within 2km of ${address}`, { limit: 5 });
    console.log(res.results);
  }

  return <button disabled={!ready} onClick={() => findNearest("10 Downing Street, London")}>Find Nearby</button>;
}
```

---

## 3. MapLibre GL Drop-in Control (`texspace/maplibre`)

Zero external CSS, self-contained `IControl` with viewport proximity bias, fly-to / fitBounds polygon framing, optional click-to-reverse, and custom GeoJSON polygon overlay rendering (`ctrl.setOverlay(geometry)`):

```ts
import maplibregl from "maplibre-gl";
import { TexspaceControl } from "texspace/maplibre";

const map = new maplibregl.Map({
  container: "map",
  style: "https://tiles.openfreemap.org/styles/liberty",
  center: [-122.4194, 37.7749],
  zoom: 12,
});

const ctrl = new TexspaceControl("https://shards.texspace.dev/txg/v2", {
  maplibre: maplibregl,
  placeholder: "Search addresses, coordinates, H3/S2, Plus Codes...",
  proximity: true,
  reverseOnClick: true,
  theme: "auto",
  onSelect: (hit) => {
    if (hit.geometry) ctrl.setOverlay(hit.geometry);
  },
  onReverse: (rev) => {
    console.log("Clicked:", rev.results[0]?.label);
  },
});

map.addControl(ctrl, "top-left");
```

### Pre-Warming Interactive Demos (`geo.warm()`)

Use non-blocking background `geo.warm()` to pre-populate the shared transport cache (in-flight coalescing + 24 MB LRU + browser `caches.open`) during idle time or on sample-chip hover — it automatically yields to interactive user queries and respects `navigator.connection.saveData`:

```ts
const client = await ctrl.getClient();
client.warm(
  [
    "10 Downing Street, London, SW1A 2AA",
    "4865 Mission St Apt 4B, San Francisco, CA 94112",
    { type: "timezone", lat: 37.7749, lon: -122.4194 },
  ],
  { delayMs: 40 }
);
```
