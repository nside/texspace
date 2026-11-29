use anyhow::Result;
use rusqlite::Connection;

pub const SCHEMA_VERSION: &str = "1";
pub const ROUTER_SCHEMA_VERSION: &str = "3";

pub fn apply_build_pragmas(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        PRAGMA page_size = 16384;
        PRAGMA journal_mode = OFF;
        PRAGMA synchronous = OFF;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -500000;
        PRAGMA locking_mode = EXCLUSIVE;
        ",
    )?;
    Ok(())
}

pub fn create_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE meta (
            key TEXT PRIMARY KEY,
            val TEXT NOT NULL
        );

        CREATE TABLE attributes (
            attr_id      INTEGER PRIMARY KEY,
            norm         TEXT NOT NULL,
            idf          REAL NOT NULL,
            entity_count INTEGER NOT NULL,
            cell_count   INTEGER NOT NULL,
            footprint    BLOB NOT NULL
        );

        CREATE TABLE trigram_postings (
            gram     INTEGER PRIMARY KEY,
            postings BLOB NOT NULL
        );

        CREATE TABLE attr_entity_cells (
            attr_id   INTEGER NOT NULL,
            cell_id   INTEGER NOT NULL,
            entity_id INTEGER NOT NULL,
            PRIMARY KEY (attr_id, cell_id, entity_id)
        ) WITHOUT ROWID;

        CREATE TABLE entities (
            entity_id  INTEGER PRIMARY KEY,
            source     INTEGER NOT NULL,
            layer      INTEGER NOT NULL,
            source_id  TEXT NOT NULL,
            name       TEXT NOT NULL,
            lat        REAL NOT NULL,
            lon        REAL NOT NULL,
            popularity REAL NOT NULL,
            parents    BLOB NOT NULL,
            geom_wkb   BLOB NOT NULL
        );

        CREATE TABLE addresses (
            street_entity_id INTEGER NOT NULL,
            housenumber      TEXT NOT NULL,
            lat              REAL NOT NULL,
            lon              REAL NOT NULL,
            postcode         TEXT NOT NULL,
            PRIMARY KEY (street_entity_id, housenumber)
        ) WITHOUT ROWID;

        CREATE TABLE parcels (
            parcel_id        INTEGER PRIMARY KEY,
            apn_norm         TEXT NOT NULL,
            apn_display      TEXT NOT NULL,
            street_entity_id INTEGER,
            from_number      TEXT NOT NULL,
            to_number        TEXT NOT NULL,
            from_num_int     INTEGER,
            to_num_int       INTEGER,
            lat              REAL NOT NULL,
            lon              REAL NOT NULL,
            postcode         TEXT NOT NULL,
            geom_wkb         BLOB NOT NULL
        );

        CREATE TABLE wof_labels (
            wof_id    INTEGER PRIMARY KEY,
            name      TEXT NOT NULL,
            shortcode TEXT NOT NULL,
            layer     INTEGER NOT NULL
        );

        CREATE TABLE admin_attrs (
            norm  TEXT PRIMARY KEY,
            layer INTEGER NOT NULL,
            pop   REAL NOT NULL
        ) WITHOUT ROWID;
        ",
    )?;
    Ok(())
}

pub fn finalize_build(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE UNIQUE INDEX idx_attributes_norm ON attributes(norm);
        CREATE INDEX idx_entities_layer_lat_lon ON entities(layer, lat, lon);
        CREATE INDEX idx_parcels_apn ON parcels(apn_norm);
        CREATE INDEX idx_parcels_lat_lon ON parcels(lat, lon);
        CREATE INDEX idx_parcels_street_range ON parcels(street_entity_id, from_num_int, to_num_int);
        CREATE INDEX idx_parcels_street_exact ON parcels(street_entity_id, from_number);
        ANALYZE;
        PRAGMA locking_mode = NORMAL;
        PRAGMA journal_mode = DELETE;
        ",
    )?;
    Ok(())
}

pub fn create_parcels_only_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE meta (
            key TEXT PRIMARY KEY,
            val TEXT NOT NULL
        );

        CREATE TABLE parcels (
            parcel_id        INTEGER PRIMARY KEY,
            apn_norm         TEXT NOT NULL,
            apn_display      TEXT NOT NULL,
            street_entity_id INTEGER,
            from_number      TEXT NOT NULL,
            to_number        TEXT NOT NULL,
            from_num_int     INTEGER,
            to_num_int       INTEGER,
            lat              REAL NOT NULL,
            lon              REAL NOT NULL,
            postcode         TEXT NOT NULL,
            geom_wkb         BLOB NOT NULL
        );
        ",
    )?;
    Ok(())
}

pub fn finalize_parcels_build(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE INDEX idx_parcels_apn ON parcels(apn_norm);
        CREATE INDEX idx_parcels_lat_lon ON parcels(lat, lon);
        CREATE INDEX idx_parcels_street_range ON parcels(street_entity_id, from_num_int, to_num_int);
        CREATE INDEX idx_parcels_street_exact ON parcels(street_entity_id, from_number);
        ANALYZE;
        PRAGMA locking_mode = NORMAL;
        PRAGMA journal_mode = DELETE;
        ",
    )?;
    Ok(())
}

pub fn create_buildings_only_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE meta (
            key TEXT PRIMARY KEY,
            val TEXT NOT NULL
        );

        CREATE TABLE buildings (
            s2_cell_16 INTEGER NOT NULL,
            lat        REAL NOT NULL,
            lon        REAL NOT NULL,
            area_m2    REAL NOT NULL
        );
        ",
    )?;
    Ok(())
}

pub fn finalize_buildings_build(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE INDEX idx_buildings_cell ON buildings(s2_cell_16);
        ANALYZE;
        PRAGMA locking_mode = NORMAL;
        PRAGMA journal_mode = DELETE;
        ",
    )?;
    Ok(())
}

pub fn create_router_tables(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE meta (
            key TEXT PRIMARY KEY,
            val TEXT NOT NULL
        );

        CREATE TABLE shards (
            shard_id     INTEGER PRIMARY KEY,
            name         TEXT NOT NULL UNIQUE,
            core_path    TEXT NOT NULL,
            parcels_path TEXT NOT NULL,
            min_lat      REAL NOT NULL,
            min_lon      REAL NOT NULL,
            max_lat      REAL NOT NULL,
            max_lon      REAL NOT NULL,
            entities     INTEGER NOT NULL,
            attributes   INTEGER NOT NULL,
            parcels      INTEGER NOT NULL
        );

        CREATE TABLE attr_shards (
            norm       TEXT PRIMARY KEY,
            shard_mask BLOB NOT NULL,
            top_shards BLOB NOT NULL DEFAULT X''
        ) WITHOUT ROWID;

        CREATE TABLE apn_shards (
            apn_norm   TEXT PRIMARY KEY,
            shard_mask BLOB NOT NULL
        ) WITHOUT ROWID;

        CREATE TABLE admin_places (
            place_id INTEGER PRIMARY KEY,
            norm     TEXT NOT NULL,
            shard_id INTEGER NOT NULL,
            pop      REAL NOT NULL
        );

        CREATE TABLE admin_trigrams (
            gram     INTEGER PRIMARY KEY,
            postings BLOB NOT NULL
        );
        ",
    )?;
    Ok(())
}

pub fn finalize_router_build(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "
        ANALYZE;
        PRAGMA locking_mode = NORMAL;
        PRAGMA journal_mode = DELETE;
        ",
    )?;
    Ok(())
}

pub fn apply_read_pragmas(conn: &Connection) -> Result<()> {
    apply_read_pragmas_with_budget(conn, 4_294_967_296, 131_072)
}

pub fn apply_read_pragmas_with_budget(
    conn: &Connection,
    mmap_bytes: i64,
    cache_kb: i64,
) -> Result<()> {
    conn.execute_batch(&format!(
        "
        PRAGMA query_only = ON;
        PRAGMA temp_store = MEMORY;
        PRAGMA mmap_size = {mmap_bytes};
        PRAGMA cache_size = -{cache_kb};
        "
    ))?;
    Ok(())
}
