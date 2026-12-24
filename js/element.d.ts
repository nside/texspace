import type {
  OpenOptions,
  RangeStats,
  Texspace,
  TxgHit,
  TxgSearchResponse,
  TxgVerifyResponse,
  WarmItem,
  WarmOptions,
  WarmResponse,
} from "./index.js";

export const DEFAULT_TXG_URL: string;
export const DEFAULT_GEOIP_URL: string;

export interface GeoipFocus {
  lat: number;
  lon: number;
  city: string;
  region: string;
  countryCode: string;
  countryName: string;
  timezone: string;
  label: string;
  ts: number;
}

/** Resolve city-level `[lat, lon]` focus via GeoIP (cached in memory + `sessionStorage`). */
export function resolveGeoipFocus(
  url?: string,
  fetchImpl?: typeof globalThis.fetch | null
): Promise<GeoipFocus | null>;

export interface TexspaceAddressDetail {
  label: string;
  addressLine1: string;
  addressLine2: string;
  housenumber: string;
  street: string;
  unit: string;
  city: string;
  county: string;
  region: string;
  postcode: string;
  country: string;
  /** ISO 3166-1 alpha-2 country code, or an empty string when unknown. */
  countryCode: string;
  lat: number | null;
  lon: number | null;
  apn: string;
  layer: string;
  matchLevel: string;
  confidence: number;
  deliverable: boolean;
  verified: boolean;
  status: string;
  formattedLines: string[];
  corrections: string[];
  conflictingTokens: string[];
  hit: TxgHit | null;
  verification: TxgVerifyResponse | null;
  rangeStats: (RangeStats & { elapsed_ms?: number }) | null;
}

/** Extract normalized checkout/shipping fields from a `TxgHit` and optional `TxgVerifyResponse`. */
export function extractAddressDetail(
  hit: TxgHit | null | undefined,
  verification?: TxgVerifyResponse | null,
  rangeStats?: (RangeStats & { elapsed_ms?: number }) | null
): TexspaceAddressDetail;

/** Autofill sibling `<input>` / `<select>` elements inside a form matching `autocomplete` or `data-texspace`. */
export function autofillFormFields(
  container: ParentNode | null | undefined,
  detail: TexspaceAddressDetail,
  excludeEl?: Element | null
): number;

/**
 * Zero-dependency `<texspace-address-input>` Web Component for serverless address autocomplete
 * and automatic `<form>` autofill over static HTTP 206 Range requests.
 */
export class TexspaceAddressInputElement extends HTMLElement {
  static formAssociated: boolean;
  static observedAttributes: string[];

  src: string;
  value: string;
  placeholder: string;
  name: string;
  theme: "auto" | "light" | "dark";
  limit: number;
  debounceMs: number;
  minLength: number;
  autofill: boolean;
  verify: boolean;
  showStats: boolean;
  prefetch: boolean;
  /** Origin-IP focus endpoint (default false, `"auto"` -> `https://api.texspace.dev/v1/geoip`, custom URL, or `false`/`"off"`). */
  geoip: string | false;
  readonly geoipLocation: GeoipFocus | null;
  readonly resolvedFocus: [number, number] | null;
  disabled: boolean;
  required: boolean;
  client: Texspace | Promise<Texspace> | null;
  openOptions: OpenOptions;
  readonly selectedAddress: TexspaceAddressDetail | null;

  getClient(): Promise<Texspace>;
  warm(items: WarmItem[], options?: WarmOptions): Promise<WarmResponse>;
  query(text: string, options?: { selectFirst?: boolean }): Promise<TxgSearchResponse | null>;
  clear(focusInput?: boolean): void;
}

/** Register `<texspace-address-input>` (idempotent, SSR-safe). */
export function defineTexspaceAddressInput(tagName?: string): boolean;

declare global {
  interface HTMLElementTagNameMap {
    "texspace-address-input": TexspaceAddressInputElement;
  }
}

export default TexspaceAddressInputElement;
