/**
 * `texspace/react` — Thin, zero-JSX-build React wrapper around `<texspace-address-input>`
 * plus the `useTexspace()` hook for serverless planet-scale geocoding in React / Next.js.
 *
 * SSR-safe (Next.js App Router / Pages Router / Remix / Astro). Zero runtime dependencies beyond React.
 */

import {
  createElement,
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";
import { Texspace } from "./index.js";
import {
  DEFAULT_GEOIP_URL,
  DEFAULT_TXG_URL,
  defineTexspaceAddressInput,
  extractAddressDetail,
  resolveGeoipFocus,
} from "./element.js";

export {
  DEFAULT_GEOIP_URL,
  DEFAULT_TXG_URL,
  defineTexspaceAddressInput,
  extractAddressDetail,
  resolveGeoipFocus,
};

/**
 * Drop-in serverless checkout & address autocomplete component for React / Next.js.
 *
 * Wraps the native `<texspace-address-input>` Web Component with typed props, controlled/uncontrolled
 * `value`, automatic `<form>` autofill, optional deliverability verification, and zero API fees.
 */
export const TexspaceAddressInput = forwardRef(function TexspaceAddressInput(props, forwardedRef) {
  const {
    src = DEFAULT_TXG_URL,
    client,
    openOptions,
    value,
    defaultValue,
    placeholder = "Start typing an address...",
    name,
    id,
    className,
    style,
    limit = 5,
    debounceMs = 120,
    minLength = 2,
    focus,
    geoip = true,
    theme = "auto",
    autofill = true,
    verify = false,
    showStats = true,
    prefetch = true,
    disabled = false,
    required = false,
    "aria-label": ariaLabel,
    onSelect,
    onResults,
    onGeoip,
    onChange,
    onClear,
    onError,
  } = props;

  const innerRef = useRef(null);
  const callbacksRef = useRef({ onSelect, onResults, onGeoip, onChange, onClear, onError });
  callbacksRef.current = { onSelect, onResults, onGeoip, onChange, onClear, onError };

  useImperativeHandle(forwardedRef, () => innerRef.current, []);

  // Ensure custom element is registered on client mount (SSR-safe).
  useEffect(() => {
    defineTexspaceAddressInput();
  }, []);

  // Sync JS-only properties (`client`, `openOptions`).
  useEffect(() => {
    const el = innerRef.current;
    if (!el) return;
    if (openOptions !== undefined) el.openOptions = openOptions;
    if (client !== undefined) el.client = client;
  }, [client, openOptions]);

  // Sync controlled `value` (or initial `defaultValue`).
  useEffect(() => {
    const el = innerRef.current;
    if (!el) return;
    if (value !== undefined && el.value !== String(value)) {
      el.value = String(value);
    }
  }, [value]);

  useEffect(() => {
    const el = innerRef.current;
    if (!el || value !== undefined || defaultValue === undefined) return;
    el.value = String(defaultValue);
  }, []);

  // Wire CustomElement DOM events to React callbacks.
  useEffect(() => {
    const el = innerRef.current;
    if (!el) return;

    const handleSelect = (ev) => {
      callbacksRef.current.onSelect?.(ev.detail);
    };
    const handleResults = (ev) => {
      callbacksRef.current.onResults?.(ev.detail);
    };
    const handleInput = () => {
      callbacksRef.current.onChange?.(el.value);
    };
    const handleClear = () => {
      callbacksRef.current.onChange?.("");
      callbacksRef.current.onClear?.();
    };
    const handleError = (ev) => {
      callbacksRef.current.onError?.(ev.detail);
    };
    const handleGeoip = (ev) => {
      callbacksRef.current.onGeoip?.(ev.detail);
    };

    el.addEventListener("texspace:select", handleSelect);
    el.addEventListener("texspace:results", handleResults);
    el.addEventListener("texspace:geoip", handleGeoip);
    el.addEventListener("input", handleInput);
    el.addEventListener("texspace:clear", handleClear);
    el.addEventListener("texspace:error", handleError);
    return () => {
      el.removeEventListener("texspace:select", handleSelect);
      el.removeEventListener("texspace:results", handleResults);
      el.removeEventListener("texspace:geoip", handleGeoip);
      el.removeEventListener("input", handleInput);
      el.removeEventListener("texspace:clear", handleClear);
      el.removeEventListener("texspace:error", handleError);
    };
  }, []);

  const focusAttr =
    Array.isArray(focus) && focus.length === 2 && Number.isFinite(focus[0]) && Number.isFinite(focus[1])
      ? `${focus[0]},${focus[1]}`
      : undefined;

  const geoipAttr =
    geoip === false || geoip === "off"
      ? "off"
      : typeof geoip === "string" && geoip.trim().length > 0
        ? geoip
        : "auto";

  return createElement("texspace-address-input", {
    ref: innerRef,
    id,
    class: className,
    className,
    style,
    src,
    name,
    placeholder,
    theme,
    limit: String(limit),
    debounce: String(debounceMs),
    "min-length": String(minLength),
    focus: focusAttr,
    geoip: geoipAttr,
    autofill: autofill ? "true" : "false",
    verify: verify ? "" : undefined,
    "show-stats": showStats ? "true" : "false",
    prefetch: prefetch ? "true" : "false",
    disabled: disabled ? "" : undefined,
    required: required ? "" : undefined,
    "aria-label": ariaLabel,
    suppressHydrationWarning: true,
  });
});

/**
 * React hook for direct programmatic access to a serverless `Texspace` WASM client.
 */
export function useTexspace(source = DEFAULT_TXG_URL, options = {}) {
  const [client, setClient] = useState(null);
  const [error, setError] = useState(null);
  const clientRef = useRef(null);
  const optionsRef = useRef(options);
  optionsRef.current = options;

  useEffect(() => {
    let cancelled = false;
    const target = source || DEFAULT_TXG_URL;
    const openPromise =
      typeof target === "string"
        ? target.endsWith(".txg")
          ? Texspace.openShard(target, optionsRef.current)
          : Texspace.open(target, optionsRef.current)
        : Promise.resolve(target);

    openPromise
      .then((geo) => {
        if (cancelled) return;
        clientRef.current = geo;
        setClient(geo);
        setError(null);
        if (optionsRef.current?.prefetch !== false) {
          const pf = optionsRef.current?.prefetchFocus;
          if (Array.isArray(pf) && pf.length === 2) {
            geo.prefetch(pf[0], pf[1]).catch(() => {});
          } else {
            geo.prefetch().catch(() => {});
          }
        }
      })
      .catch((err) => {
        if (!cancelled) setError(err);
      });

    return () => {
      cancelled = true;
    };
  }, [source]);

  const ensure = useCallback(async () => {
    if (clientRef.current) return clientRef.current;
    const target = source || DEFAULT_TXG_URL;
    const geo =
      typeof target === "string"
        ? target.endsWith(".txg")
          ? await Texspace.openShard(target, optionsRef.current)
          : await Texspace.open(target, optionsRef.current)
        : await target;
    clientRef.current = geo;
    return geo;
  }, [source]);

  return useMemo(
    () => ({
      client,
      ready: Boolean(client),
      error,
      search: async (q, opts) => (await ensure()).search(q, opts),
      verify: async (q, opts) => (await ensure()).verify(q, opts),
      autocomplete: async (prefix, opts) => (await ensure()).autocomplete(prefix, opts),
      reverse: async (lat, lon, opts) => (await ensure()).reverse(lat, lon, opts),
      structured: async (q, opts) => (await ensure()).structured(q, opts),
      timezone: async (lat, lon, opts) => (await ensure()).timezone(lat, lon, opts),
      lookupLayer: async (layerPath, lat, lon, opts) => (await ensure()).lookupLayer(layerPath, lat, lon, opts),
      enrich: async (lat, lon, opts) => (await ensure()).enrich(lat, lon, opts),
      nearby: async (qOrOpts, opts) => (await ensure()).nearby(qOrOpts, opts),
      mountOverlay: async (name, sites) => (await ensure()).mountOverlay(name, sites),
      mountGeoJSON: async (name, gj) => (await ensure()).mountGeoJSON(name, gj),
      unmountOverlay: async (name) => (await ensure()).unmountOverlay(name),
      batch: async (queries, opts) => (await ensure()).batch(queries, opts),
      prefetch: async (lat, lon) => (await ensure()).prefetch(lat, lon),
      warm: async (items, opts) => (await ensure()).warm(items, opts),
    }),
    [client, error, ensure]
  );
}

export default TexspaceAddressInput;
