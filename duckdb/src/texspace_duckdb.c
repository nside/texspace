/*
 * Native DuckDB C-API Loadable Extension for texspace.
 *
 * Exposes vectorized, Rayon-parallelized offline spatial SQL functions directly inside DuckDB:
 *   - texspace_geocode(db_path VARCHAR, query VARCHAR)
 *       -> STRUCT(label VARCHAR, lat DOUBLE, lon DOUBLE, match_level VARCHAR,
 *                 confidence DOUBLE, housenumber VARCHAR, unit VARCHAR, apn VARCHAR)
 *   - texspace_geocode_json(db_path VARCHAR, query VARCHAR) -> VARCHAR
 *   - texspace_reverse(db_path VARCHAR, lat DOUBLE, lon DOUBLE) -> VARCHAR
 *   - texspace_geoip(db_path VARCHAR, ip VARCHAR) -> VARCHAR
 *   - texspace_timezone(db_path VARCHAR, lat DOUBLE, lon DOUBLE) -> VARCHAR
 *   - texspace_version() -> VARCHAR
 */

#define DUCKDB_EXTENSION_NAME texspace
#include "duckdb_extension.h"

DUCKDB_EXTENSION_EXTERN;

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    uint8_t found;
    double lat;
    double lon;
    double confidence;
    char *label;
    char *match_level;
    char *housenumber;
    char *unit;
    char *apn;
} TexspaceGeocodeRow;

extern const char *texspace_version(void);
extern void texspace_free_string(char *ptr);
extern void texspace_free_geocode_rows(TexspaceGeocodeRow *rows, size_t count);
extern void texspace_free_string_array(char **arr, size_t count);

extern int32_t texspace_cached_geocode_batch(
    const char *const *db_ptrs,
    const size_t *db_lens,
    const char *const *q_ptrs,
    const size_t *q_lens,
    size_t count,
    TexspaceGeocodeRow *out_rows,
    char **out_err);

extern int32_t texspace_cached_geocode_json_batch(
    const char *const *db_ptrs,
    const size_t *db_lens,
    const char *const *q_ptrs,
    const size_t *q_lens,
    size_t count,
    char **out_jsons,
    char **out_err);

extern int32_t texspace_cached_reverse_batch(
    const char *const *db_ptrs,
    const size_t *db_lens,
    const double *lats,
    const double *lons,
    const uint8_t *valid,
    size_t count,
    char **out_jsons,
    char **out_err);

extern int32_t texspace_cached_geoip_batch(
    const char *const *db_ptrs,
    const size_t *db_lens,
    const char *const *ip_ptrs,
    const size_t *ip_lens,
    size_t count,
    char **out_jsons,
    char **out_err);

extern int32_t texspace_cached_timezone_batch(
    const char *const *db_ptrs,
    const size_t *db_lens,
    const double *lats,
    const double *lons,
    const uint8_t *valid,
    size_t count,
    char **out_jsons,
    char **out_err);

static void extract_varchar_column(
    duckdb_vector vec,
    idx_t count,
    const char **ptrs,
    size_t *lens) {
    duckdb_string_t *data = (duckdb_string_t *)duckdb_vector_get_data(vec);
    uint64_t *validity = duckdb_vector_get_validity(vec);
    for (idx_t i = 0; i < count; i++) {
        if (validity && !duckdb_validity_row_is_valid(validity, i)) {
            ptrs[i] = NULL;
            lens[i] = 0;
        } else {
            ptrs[i] = duckdb_string_t_data(&data[i]);
            lens[i] = (size_t)duckdb_string_t_length(data[i]);
        }
    }
}

static void assign_optional_string(
    duckdb_vector vec,
    uint64_t *validity,
    idx_t row,
    const char *s) {
    if (s != NULL) {
        duckdb_vector_assign_string_element_len(vec, row, s, strlen(s));
    } else {
        duckdb_validity_set_row_invalid(validity, row);
    }
}

static void fn_texspace_version(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    (void)info;
    idx_t size = duckdb_data_chunk_get_size(input);
    const char *ver = texspace_version();
    size_t len = strlen(ver);
    for (idx_t i = 0; i < size; i++) {
        duckdb_vector_assign_string_element_len(output, i, ver, len);
    }
}

static void fn_texspace_geocode(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    idx_t size = duckdb_data_chunk_get_size(input);
    if (size == 0) {
        return;
    }

    const char **db_ptrs = (const char **)calloc((size_t)size, sizeof(char *));
    size_t *db_lens = (size_t *)calloc((size_t)size, sizeof(size_t));
    const char **q_ptrs = (const char **)calloc((size_t)size, sizeof(char *));
    size_t *q_lens = (size_t *)calloc((size_t)size, sizeof(size_t));
    TexspaceGeocodeRow *rows = (TexspaceGeocodeRow *)calloc((size_t)size, sizeof(TexspaceGeocodeRow));
    if (!db_ptrs || !db_lens || !q_ptrs || !q_lens || !rows) {
        free(db_ptrs); free(db_lens); free(q_ptrs); free(q_lens); free(rows);
        duckdb_scalar_function_set_error(info, "texspace_geocode: out of memory");
        return;
    }

    extract_varchar_column(duckdb_data_chunk_get_vector(input, 0), size, db_ptrs, db_lens);
    extract_varchar_column(duckdb_data_chunk_get_vector(input, 1), size, q_ptrs, q_lens);

    char *err = NULL;
    int32_t rc = texspace_cached_geocode_batch(
        db_ptrs, db_lens, q_ptrs, q_lens, (size_t)size, rows, &err);
    if (rc != 0) {
        duckdb_scalar_function_set_error(info, err ? err : "texspace_geocode failed");
        if (err) texspace_free_string(err);
        free(db_ptrs); free(db_lens); free(q_ptrs); free(q_lens); free(rows);
        return;
    }

    duckdb_vector_ensure_validity_writable(output);
    uint64_t *struct_val = duckdb_vector_get_validity(output);

    duckdb_vector v_label = duckdb_struct_vector_get_child(output, 0);
    duckdb_vector v_lat   = duckdb_struct_vector_get_child(output, 1);
    duckdb_vector v_lon   = duckdb_struct_vector_get_child(output, 2);
    duckdb_vector v_lvl   = duckdb_struct_vector_get_child(output, 3);
    duckdb_vector v_conf  = duckdb_struct_vector_get_child(output, 4);
    duckdb_vector v_hn    = duckdb_struct_vector_get_child(output, 5);
    duckdb_vector v_unit  = duckdb_struct_vector_get_child(output, 6);
    duckdb_vector v_apn   = duckdb_struct_vector_get_child(output, 7);

    duckdb_vector_ensure_validity_writable(v_label);
    duckdb_vector_ensure_validity_writable(v_lat);
    duckdb_vector_ensure_validity_writable(v_lon);
    duckdb_vector_ensure_validity_writable(v_lvl);
    duckdb_vector_ensure_validity_writable(v_conf);
    duckdb_vector_ensure_validity_writable(v_hn);
    duckdb_vector_ensure_validity_writable(v_unit);
    duckdb_vector_ensure_validity_writable(v_apn);

    uint64_t *val_label = duckdb_vector_get_validity(v_label);
    uint64_t *val_lat   = duckdb_vector_get_validity(v_lat);
    uint64_t *val_lon   = duckdb_vector_get_validity(v_lon);
    uint64_t *val_lvl   = duckdb_vector_get_validity(v_lvl);
    uint64_t *val_conf  = duckdb_vector_get_validity(v_conf);
    uint64_t *val_hn    = duckdb_vector_get_validity(v_hn);
    uint64_t *val_unit  = duckdb_vector_get_validity(v_unit);
    uint64_t *val_apn   = duckdb_vector_get_validity(v_apn);

    double *lat_data  = (double *)duckdb_vector_get_data(v_lat);
    double *lon_data  = (double *)duckdb_vector_get_data(v_lon);
    double *conf_data = (double *)duckdb_vector_get_data(v_conf);

    for (idx_t i = 0; i < size; i++) {
        if (db_ptrs[i] == NULL || q_ptrs[i] == NULL || rows[i].found == 0) {
            duckdb_validity_set_row_invalid(struct_val, i);
            duckdb_validity_set_row_invalid(val_label, i);
            duckdb_validity_set_row_invalid(val_lat, i);
            duckdb_validity_set_row_invalid(val_lon, i);
            duckdb_validity_set_row_invalid(val_lvl, i);
            duckdb_validity_set_row_invalid(val_conf, i);
            duckdb_validity_set_row_invalid(val_hn, i);
            duckdb_validity_set_row_invalid(val_unit, i);
            duckdb_validity_set_row_invalid(val_apn, i);
            continue;
        }
        assign_optional_string(v_label, val_label, i, rows[i].label);
        lat_data[i] = rows[i].lat;
        lon_data[i] = rows[i].lon;
        assign_optional_string(v_lvl, val_lvl, i, rows[i].match_level);
        conf_data[i] = rows[i].confidence;
        assign_optional_string(v_hn, val_hn, i, rows[i].housenumber);
        assign_optional_string(v_unit, val_unit, i, rows[i].unit);
        assign_optional_string(v_apn, val_apn, i, rows[i].apn);
    }

    texspace_free_geocode_rows(rows, (size_t)size);
    free(db_ptrs); free(db_lens); free(q_ptrs); free(q_lens); free(rows);
}

static void run_str_str_json_batch(
    duckdb_function_info info,
    duckdb_data_chunk input,
    duckdb_vector output,
    int32_t (*batch_fn)(const char *const *, const size_t *, const char *const *, const size_t *, size_t, char **, char **)) {
    idx_t size = duckdb_data_chunk_get_size(input);
    if (size == 0) {
        return;
    }
    const char **a_ptrs = (const char **)calloc((size_t)size, sizeof(char *));
    size_t *a_lens = (size_t *)calloc((size_t)size, sizeof(size_t));
    const char **b_ptrs = (const char **)calloc((size_t)size, sizeof(char *));
    size_t *b_lens = (size_t *)calloc((size_t)size, sizeof(size_t));
    char **outs = (char **)calloc((size_t)size, sizeof(char *));
    if (!a_ptrs || !a_lens || !b_ptrs || !b_lens || !outs) {
        free(a_ptrs); free(a_lens); free(b_ptrs); free(b_lens); free(outs);
        duckdb_scalar_function_set_error(info, "texspace: out of memory");
        return;
    }
    extract_varchar_column(duckdb_data_chunk_get_vector(input, 0), size, a_ptrs, a_lens);
    extract_varchar_column(duckdb_data_chunk_get_vector(input, 1), size, b_ptrs, b_lens);

    char *err = NULL;
    int32_t rc = batch_fn(a_ptrs, a_lens, b_ptrs, b_lens, (size_t)size, outs, &err);
    if (rc != 0) {
        duckdb_scalar_function_set_error(info, err ? err : "texspace call failed");
        if (err) texspace_free_string(err);
        free(a_ptrs); free(a_lens); free(b_ptrs); free(b_lens); free(outs);
        return;
    }
    duckdb_vector_ensure_validity_writable(output);
    uint64_t *out_val = duckdb_vector_get_validity(output);
    for (idx_t i = 0; i < size; i++) {
        assign_optional_string(output, out_val, i, outs[i]);
    }
    texspace_free_string_array(outs, (size_t)size);
    free(a_ptrs); free(a_lens); free(b_ptrs); free(b_lens); free(outs);
}

static void run_str_latlon_json_batch(
    duckdb_function_info info,
    duckdb_data_chunk input,
    duckdb_vector output,
    int32_t (*batch_fn)(const char *const *, const size_t *, const double *, const double *, const uint8_t *, size_t, char **, char **)) {
    idx_t size = duckdb_data_chunk_get_size(input);
    if (size == 0) {
        return;
    }
    const char **db_ptrs = (const char **)calloc((size_t)size, sizeof(char *));
    size_t *db_lens = (size_t *)calloc((size_t)size, sizeof(size_t));
    uint8_t *valid = (uint8_t *)calloc((size_t)size, sizeof(uint8_t));
    char **outs = (char **)calloc((size_t)size, sizeof(char *));
    if (!db_ptrs || !db_lens || !valid || !outs) {
        free(db_ptrs); free(db_lens); free(valid); free(outs);
        duckdb_scalar_function_set_error(info, "texspace: out of memory");
        return;
    }
    extract_varchar_column(duckdb_data_chunk_get_vector(input, 0), size, db_ptrs, db_lens);
    duckdb_vector lat_vec = duckdb_data_chunk_get_vector(input, 1);
    duckdb_vector lon_vec = duckdb_data_chunk_get_vector(input, 2);
    const double *lats = (const double *)duckdb_vector_get_data(lat_vec);
    const double *lons = (const double *)duckdb_vector_get_data(lon_vec);
    uint64_t *lat_val = duckdb_vector_get_validity(lat_vec);
    uint64_t *lon_val = duckdb_vector_get_validity(lon_vec);
    for (idx_t i = 0; i < size; i++) {
        bool ok_lat = !lat_val || duckdb_validity_row_is_valid(lat_val, i);
        bool ok_lon = !lon_val || duckdb_validity_row_is_valid(lon_val, i);
        valid[i] = (db_ptrs[i] != NULL && ok_lat && ok_lon) ? 1 : 0;
    }

    char *err = NULL;
    int32_t rc = batch_fn(db_ptrs, db_lens, lats, lons, valid, (size_t)size, outs, &err);
    if (rc != 0) {
        duckdb_scalar_function_set_error(info, err ? err : "texspace call failed");
        if (err) texspace_free_string(err);
        free(db_ptrs); free(db_lens); free(valid); free(outs);
        return;
    }
    duckdb_vector_ensure_validity_writable(output);
    uint64_t *out_val = duckdb_vector_get_validity(output);
    for (idx_t i = 0; i < size; i++) {
        assign_optional_string(output, out_val, i, outs[i]);
    }
    texspace_free_string_array(outs, (size_t)size);
    free(db_ptrs); free(db_lens); free(valid); free(outs);
}

static void fn_texspace_geocode_json(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    run_str_str_json_batch(info, input, output, texspace_cached_geocode_json_batch);
}

static void fn_texspace_geoip(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    run_str_str_json_batch(info, input, output, texspace_cached_geoip_batch);
}

static void fn_texspace_reverse(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    run_str_latlon_json_batch(info, input, output, texspace_cached_reverse_batch);
}

static void fn_texspace_timezone(duckdb_function_info info, duckdb_data_chunk input, duckdb_vector output) {
    run_str_latlon_json_batch(info, input, output, texspace_cached_timezone_batch);
}

static bool register_str_str_varchar(
    duckdb_connection conn,
    const char *name,
    duckdb_scalar_function_t fn) {
    duckdb_scalar_function sf = duckdb_create_scalar_function();
    duckdb_scalar_function_set_name(sf, name);
    duckdb_logical_type t_str = duckdb_create_logical_type(DUCKDB_TYPE_VARCHAR);
    duckdb_scalar_function_add_parameter(sf, t_str);
    duckdb_scalar_function_add_parameter(sf, t_str);
    duckdb_scalar_function_set_return_type(sf, t_str);
    duckdb_scalar_function_set_function(sf, fn);
    duckdb_state st = duckdb_register_scalar_function(conn, sf);
    duckdb_destroy_logical_type(&t_str);
    duckdb_destroy_scalar_function(&sf);
    return st == DuckDBSuccess;
}

static bool register_str_latlon_varchar(
    duckdb_connection conn,
    const char *name,
    duckdb_scalar_function_t fn) {
    duckdb_scalar_function sf = duckdb_create_scalar_function();
    duckdb_scalar_function_set_name(sf, name);
    duckdb_logical_type t_str = duckdb_create_logical_type(DUCKDB_TYPE_VARCHAR);
    duckdb_logical_type t_dbl = duckdb_create_logical_type(DUCKDB_TYPE_DOUBLE);
    duckdb_scalar_function_add_parameter(sf, t_str);
    duckdb_scalar_function_add_parameter(sf, t_dbl);
    duckdb_scalar_function_add_parameter(sf, t_dbl);
    duckdb_scalar_function_set_return_type(sf, t_str);
    duckdb_scalar_function_set_function(sf, fn);
    duckdb_state st = duckdb_register_scalar_function(conn, sf);
    duckdb_destroy_logical_type(&t_str);
    duckdb_destroy_logical_type(&t_dbl);
    duckdb_destroy_scalar_function(&sf);
    return st == DuckDBSuccess;
}

DUCKDB_EXTENSION_ENTRYPOINT(
    duckdb_connection connection,
    duckdb_extension_info info,
    struct duckdb_extension_access *access) {
    // 1. texspace_version() -> VARCHAR
    {
        duckdb_scalar_function sf = duckdb_create_scalar_function();
        duckdb_scalar_function_set_name(sf, "texspace_version");
        duckdb_logical_type t_str = duckdb_create_logical_type(DUCKDB_TYPE_VARCHAR);
        duckdb_scalar_function_set_return_type(sf, t_str);
        duckdb_scalar_function_set_function(sf, fn_texspace_version);
        duckdb_state st = duckdb_register_scalar_function(connection, sf);
        duckdb_destroy_logical_type(&t_str);
        duckdb_destroy_scalar_function(&sf);
        if (st != DuckDBSuccess) {
            access->set_error(info, "failed to register texspace_version");
            return false;
        }
    }

    // 2. texspace_geocode(db_path, query) -> STRUCT(...)
    {
        duckdb_scalar_function sf = duckdb_create_scalar_function();
        duckdb_scalar_function_set_name(sf, "texspace_geocode");
        duckdb_logical_type t_str = duckdb_create_logical_type(DUCKDB_TYPE_VARCHAR);
        duckdb_logical_type t_dbl = duckdb_create_logical_type(DUCKDB_TYPE_DOUBLE);

        duckdb_logical_type member_types[8] = {
            t_str, t_dbl, t_dbl, t_str, t_dbl, t_str, t_str, t_str
        };
        const char *member_names[8] = {
            "label", "lat", "lon", "match_level", "confidence", "housenumber", "unit", "apn"
        };
        duckdb_logical_type ret_struct = duckdb_create_struct_type(member_types, member_names, 8);

        duckdb_scalar_function_add_parameter(sf, t_str);
        duckdb_scalar_function_add_parameter(sf, t_str);
        duckdb_scalar_function_set_return_type(sf, ret_struct);
        duckdb_scalar_function_set_function(sf, fn_texspace_geocode);
        duckdb_state st = duckdb_register_scalar_function(connection, sf);

        duckdb_destroy_logical_type(&ret_struct);
        duckdb_destroy_logical_type(&t_str);
        duckdb_destroy_logical_type(&t_dbl);
        duckdb_destroy_scalar_function(&sf);
        if (st != DuckDBSuccess) {
            access->set_error(info, "failed to register texspace_geocode");
            return false;
        }
    }

    // 3. JSON scalar functions
    if (!register_str_str_varchar(connection, "texspace_geocode_json", fn_texspace_geocode_json) ||
        !register_str_str_varchar(connection, "texspace_geoip", fn_texspace_geoip) ||
        !register_str_latlon_varchar(connection, "texspace_reverse", fn_texspace_reverse) ||
        !register_str_latlon_varchar(connection, "texspace_timezone", fn_texspace_timezone)) {
        access->set_error(info, "failed to register texspace JSON scalar functions");
        return false;
    }

    return true;
}
