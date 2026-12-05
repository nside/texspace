#ifndef TEXSPACE_H
#define TEXSPACE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct TexspaceHandle TexspaceHandle;
typedef struct TexspaceTxgHandle TexspaceTxgHandle;

/* Open a single SQLite index (.db), partitioned SQLite dir (router.db), or local mmap TXG v2/v3 dir/file. */
TexspaceHandle* texspace_open(const char* db_path);

/* Open a SQLite or TXG index with private overlays (overlays_json: JSON string array or NULL). */
TexspaceHandle* texspace_open_with_overlays(const char* db_path, const char* overlays_json);

/* Explicit zero-SQLite mmap TXG v2/v3 C ABI (optional; texspace_open also auto-detects TXG). */
TexspaceTxgHandle* texspace_open_txg(const char* txg_path);
void texspace_close_txg(TexspaceTxgHandle* handle);
char* texspace_txg_search_json(const TexspaceTxgHandle* handle, const char* query, size_t limit, double focus_lat, double focus_lon);
char* texspace_txg_reverse_json(const TexspaceTxgHandle* handle, double lat, double lon, size_t limit);
char* texspace_txg_verify_json(const TexspaceTxgHandle* handle, const char* query, double focus_lat, double focus_lon);
char* texspace_txg_autocomplete_json(const TexspaceTxgHandle* handle, const char* prefix, size_t limit, double focus_lat, double focus_lon);

/* Open 1..N standalone mobile SQLite packs (packs_json: JSON array of .db paths, overlays_json: JSON array or NULL). */
TexspaceHandle* texspace_open_packs(const char* packs_json, const char* overlays_json);

/* Return static library version string (do NOT free). */
const char* texspace_version(void);

/* Stream-decompress a .db.zst mobile pack into dst_path using pure-Rust ruzstd. Returns 0 on success. */
int texspace_decompress_zstd(const char* src_zst_path, const char* dst_path);

/* Close and free a TexspaceHandle. */
void texspace_close(TexspaceHandle* handle);

/* Free any UTF-8 JSON string returned by texspace_*_json functions. */
void texspace_free_string(char* ptr);

/* Engine metadata (shards, overlays, counts, bounding boxes, ranking profiles). */
char* texspace_meta_json(const TexspaceHandle* handle);

/* Freeform forward geocoding. opts_json may be NULL or JSON {limit, focus_lat, focus_lon, boundary_rect, profile, format, explain}. */
char* texspace_search_json(const TexspaceHandle* handle, const char* query, const char* opts_json);

/* Structured field-level geocoding from JSON {address, housenumber, street, unit, locality, region, postalcode, apn, profile, limit, format}. */
char* texspace_structured_json(const TexspaceHandle* handle, const char* req_json);

/* 4-tier reverse geocoding at (lat, lon). format: "compact" | "pelias" | "raw" (NULL -> "compact"). */
char* texspace_reverse_json(
    const TexspaceHandle* handle,
    double lat,
    double lon,
    double radius_m,
    size_t limit,
    const char* format
);

/* Sub-2ms prefix autocomplete. opts_json may be NULL or JSON {limit, focus_lat, focus_lon, boundary_rect, format}. */
char* texspace_autocomplete_json(const TexspaceHandle* handle, const char* prefix, const char* opts_json);

/* Relational proximity & directional search from JSON {query, what, anchor, lat, lon, radius_m, direction, limit, format}. */
char* texspace_nearby_json(const TexspaceHandle* handle, const char* req_json);

/* Parallel multi-threaded batch geocoding from a JSON array of query strings. */
char* texspace_batch_json(
    const TexspaceHandle* handle,
    const char* queries_json,
    size_t limit,
    const char* profile
);

/* Offline GeoIP lookup (IPv4/IPv6 + ASN/org + RFC private/bogon classification). */
char* texspace_geoip_json(const TexspaceHandle* handle, const char* ip);

/* Batch offline GeoIP lookup from a JSON array of IP address strings. */
char* texspace_geoip_batch_json(const TexspaceHandle* handle, const char* ips_json);

/* Offline IANA Timezone lookup at (lat, lon). Pass INT64_MIN for timestamp to use current UTC time. */
char* texspace_timezone_json(const TexspaceHandle* handle, double lat, double lon, int64_t timestamp);

/* Batch offline IANA Timezone lookup from a JSON array of {lat, lon, timestamp?, id?} objects. */
char* texspace_timezone_batch_json(const TexspaceHandle* handle, const char* points_json);

#ifdef __cplusplus
}
#endif

#endif /* TEXSPACE_H */
