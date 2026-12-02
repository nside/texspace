import type {
  OpenOptions,
  Texspace,
  TxgHit,
  TxgReverseResponse,
  TxgSearchResponse,
} from "./index.js";

export interface TexspaceControlOptions {
  /** Input placeholder text (default: `"Search any address or place..."`). */
  placeholder?: string;
  /** Maximum results returned per query (default: `5`). */
  limit?: number;
  /** Typeahead debounce delay in milliseconds (default: `120`). */
  debounceMs?: number;
  /** Minimum characters before firing autocomplete (default: `2`). */
  minLength?: number;
  /** Bias results toward the current map viewport center (default: `true`). */
  proximity?: boolean;
  /** Fly map to the selected result (default: `true`). */
  flyTo?: boolean;
  /** Default zoom level for rooftop/address selections (default: `16`). */
  zoom?: number;
  /** Drop a MapLibre Marker on the selected result (default: `true`). */
  marker?: boolean;
  /** Optional `maplibregl` namespace when using ESM bundlers where `window.maplibregl` isn't global. */
  maplibre?: { Marker: new () => { setLngLat(c: [number, number]): any; addTo(map: any): any; remove(): void } };
  /** Pre-warm `router.txg` + viewport shard root on mount (default: `true`). */
  prefetch?: boolean;
  /** Reverse-geocode when the user clicks anywhere on the map (default: `false`). */
  reverseOnClick?: boolean;
  /** Display live HTTP 206 Range RTT/KB telemetry in the dropdown footer (default: `true`). */
  showStats?: boolean;
  /** Visual theme: `"auto"` (follows `prefers-color-scheme`), `"light"`, or `"dark"`. */
  theme?: "auto" | "light" | "dark";
  /** Extra options forwarded to `Texspace.open(...)`. */
  openOptions?: OpenOptions;
  /** Callback fired when a user selects a search/autocomplete hit. */
  onSelect?: (hit: TxgHit) => void;
  /** Callback fired whenever search/autocomplete results arrive. */
  onResults?: (response: TxgSearchResponse) => void;
  /** Callback fired when `reverseOnClick` resolves a map click. */
  onReverse?: (response: TxgReverseResponse) => void;
  /** Error handler callback. */
  onError?: (error: unknown) => void;
}

/**
 * Zero-dependency MapLibre GL JS `IControl` drop-in geocoder powered by serverless
 * TXG HTTP `206 Partial Content` Range requests.
 */
export class TexspaceControl {
  constructor(
    source?: string | Texspace | Promise<Texspace>,
    options?: TexspaceControlOptions
  );

  onAdd(map: unknown): HTMLElement;
  onRemove(): void;
  clear(): void;
  query(text: string): Promise<TxgSearchResponse | null>;
  reverse(lat: number, lon: number, options?: { limit?: number }): Promise<TxgReverseResponse | null>;
  getClient(): Promise<Texspace>;
  setOverlay(geometryOrRing: { type: "Polygon" | "MultiPolygon"; coordinates: unknown } | [number, number][]): void;
  clearOverlay(): void;
}

export default TexspaceControl;
