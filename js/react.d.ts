import type { CSSProperties, ForwardRefExoticComponent, RefAttributes } from "react";
import type {
  BatchOptions,
  BatchResponse,
  EnrichOptions,
  NearbyOptions,
  OpenOptions,
  OverlaySiteInput,
  ReverseOptions,
  SearchOptions,
  Texspace,
  TxgEnrichResponse,
  TxgLayerResponse,
  TxgNearbyResponse,
  TxgPrefetchResponse,
  TxgReverseResponse,
  TxgSearchResponse,
  TxgStructuredQuery,
  TxgStructuredResponse,
  TxgTimezoneResponse,
  TxgVerifyResponse,
  WarmItem,
  WarmOptions,
  WarmResponse,
} from "./index.js";
import type { GeoipFocus, TexspaceAddressDetail, TexspaceAddressInputElement } from "./element.js";

export type { GeoipFocus, TexspaceAddressDetail, TexspaceAddressInputElement };
export {
  DEFAULT_GEOIP_URL,
  DEFAULT_TXG_URL,
  defineTexspaceAddressInput,
  extractAddressDetail,
  resolveGeoipFocus,
} from "./element.js";

export interface TexspaceAddressInputProps {
  /** Base TXG v4 archive URL or single `.txg` shard URL (default: `"https://shards.texspace.dev/txg/v4"`). */
  src?: string;
  /** Optional pre-opened `Texspace` client instance to share across components. */
  client?: Texspace | Promise<Texspace>;
  /** Extra options forwarded to `Texspace.open(...)`. */
  openOptions?: OpenOptions;
  /** Controlled input text value. */
  value?: string;
  /** Initial uncontrolled input text value. */
  defaultValue?: string;
  /** Input placeholder text (default: `"Start typing an address..."`). */
  placeholder?: string;
  /** HTML form field name. */
  name?: string;
  id?: string;
  className?: string;
  style?: CSSProperties;
  /** Maximum autocomplete suggestions (default: `5`). */
  limit?: number;
  /** Typeahead debounce in milliseconds (default: `120`). */
  debounceMs?: number;
  /** Minimum characters before querying (default: `2`). */
  minLength?: number;
  /** Optional proximity bias `[lat, lon]` (overrides automatic GeoIP focus). */
  focus?: [number, number];
  /**
   * Automatic city-level origin-IP proximity bias + regional shard prefetching.
   * Defaults to `true` (`https://api.texspace.dev/v1/geoip`). Pass a custom GeoIP URL, or `false`/`"off"` to disable.
   */
  geoip?: boolean | string;
  /** Visual theme: `"auto"`, `"light"`, or `"dark"`. */
  theme?: "auto" | "light" | "dark";
  /** Automatically fill sibling `<input>` / `<select>` elements in the enclosing `<form>` (default: `true`). */
  autofill?: boolean;
  /** Run `geo.verify()` on selection to include deliverability grade, formatted lines & corrections (default: `false`). */
  verify?: boolean;
  /** Show compact HTTP 206 RTT/KB footer in the dropdown (default: `true`). */
  showStats?: boolean;
  /** Pre-warm `router.txg` on mount/focus (default: `true`). */
  prefetch?: boolean;
  disabled?: boolean;
  required?: boolean;
  "aria-label"?: string;
  /** Fired when the user selects an address from the dropdown or presses Enter. */
  onSelect?: (detail: TexspaceAddressDetail) => void;
  /** Fired whenever search/autocomplete results arrive. */
  onResults?: (response: TxgSearchResponse) => void;
  /** Fired once origin-IP proximity focus resolves. */
  onGeoip?: (location: GeoipFocus) => void;
  /** Fired as the input text changes. */
  onChange?: (value: string) => void;
  /** Fired when the user clicks the clear button. */
  onClear?: () => void;
  /** Fired if a Range request fails. */
  onError?: (error: unknown) => void;
}

export const TexspaceAddressInput: ForwardRefExoticComponent<
  TexspaceAddressInputProps & RefAttributes<TexspaceAddressInputElement | null>
>;

export interface UseTexspaceOptions extends OpenOptions {
  /** Pre-warm `router.txg` automatically on mount (default: `true`). */
  prefetch?: boolean;
  /** Optional `[lat, lon]` to warm the enclosing regional shard root on mount. */
  prefetchFocus?: [number, number];
}

export interface UseTexspaceResult {
  client: Texspace | null;
  ready: boolean;
  error: unknown;
  search(query: string, options?: SearchOptions): Promise<TxgSearchResponse>;
  verify(query: string, options?: Pick<SearchOptions, "focus">): Promise<TxgVerifyResponse>;
  autocomplete(prefix: string, options?: SearchOptions): Promise<TxgSearchResponse>;
  reverse(lat: number, lon: number, options?: ReverseOptions): Promise<TxgReverseResponse>;
  structured(query: TxgStructuredQuery, options?: SearchOptions): Promise<TxgStructuredResponse>;
  timezone(lat: number, lon: number, options?: { tzPath?: string; timestamp?: number }): Promise<TxgTimezoneResponse>;
  lookupLayer(layerPath: string, lat: number, lon: number, options?: { includeGeometry?: boolean; maxMatches?: number; limit?: number }): Promise<TxgLayerResponse>;
  enrich(lat: number, lon: number, options?: EnrichOptions): Promise<TxgEnrichResponse>;
  nearby(queryOrOpts: string | NearbyOptions, options?: NearbyOptions): Promise<TxgNearbyResponse>;
  mountOverlay(name: string, sites: OverlaySiteInput[] | string): Promise<number>;
  mountGeoJSON(name: string, geojson: Record<string, unknown> | string): Promise<number>;
  unmountOverlay(name: string): Promise<boolean>;
  batch(queries: Array<string | { query: string }>, options?: BatchOptions): Promise<BatchResponse>;
  prefetch(lat?: number, lon?: number): Promise<TxgPrefetchResponse>;
  warm(items: WarmItem[], options?: WarmOptions): Promise<WarmResponse>;
}

export function useTexspace(
  source?: string | Texspace | Promise<Texspace>,
  options?: UseTexspaceOptions
): UseTexspaceResult;

export default TexspaceAddressInput;
