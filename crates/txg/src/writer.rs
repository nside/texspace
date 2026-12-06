//! Builders for immutable TXG v2 router (`router.txg`) and shard (`<shard>.txg`) archives.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use geo::{BoundingRect, Contains, Coord, Geometry, LineString, Point, Polygon, Simplify};
use texspace_spatial::{S2Footprint, haversine_meters};
use texspace_text::normalize_attribute;

use crate::codec::*;
use crate::format::*;
use crate::v3::{
    AdminNameEntry, PoiFence, RgeoAddr, RgeoFence, RgeoStreet, RgeoTile, decode_admin_names_block,
    encode_addr_block_v3, encode_admin_names_block, encode_attr_block_v3,
    encode_attr_shard_block_v3, encode_ent_block_v3, encode_poi_block_v3, encode_post_page_v3,
    encode_rgeo_tile, encode_router_admin_block_v3,
};

const ROUTER_ATTR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const ROUTER_ADMIN_BLOCK_TARGET_RAW: usize = 56 * 1024;
const SHARD_ATTR_BLOCK_TARGET_RAW: usize = 48 * 1024;
const SHARD_POST_BLOCK_TARGET_PAIRS: usize = 2_400;
const SHARD_POST_PAGE_TARGET_RAW: usize = 20 * 1024;
const SHARD_ENT_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADDR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADMIN_BLOCK_TARGET_RAW: usize = 64 * 1024;
const SHARD_RGEO_TILE_TARGET_RAW: usize = 16 * 1024;
const SHARD_POI_BLOCK_TARGET_RAW: usize = 24 * 1024;
const INLINE_POSTING_MAX: usize = 24;
const INLINE_POSTING_MAX_V3: usize = 64;
const ROUTER_BOOT_TOP_ADMINS_MAX: usize = 4_000;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Router Archive Writer (`router.txg`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RouterWriteStats {
    pub file_bytes: u64,
    pub root_comp_bytes: u64,
    pub root_raw_bytes: u64,
    pub attr_blocks: usize,
    pub admin_blocks: usize,
    pub total_attrs: u64,
    pub total_admins: u64,
}

pub fn write_router_txg(
    out_path: &Path,
    shards: Vec<ShardCatalogEntry>,
    mut attrs: Vec<AttrShardRow>,
    mut admins: Vec<RouterAdminRow>,
    compression: Compression,
) -> Result<RouterWriteStats> {
    attrs.sort_by(|a, b| a.attr_norm.cmp(&b.attr_norm));
    admins.sort_by(|a, b| a.name_norm.cmp(&b.name_norm).then_with(|| b.pop_q8.cmp(&a.pop_q8)));

    let mut data_buf: Vec<u8> = Vec::with_capacity(4 * 1024 * 1024);
    let mut attr_fences_rel: Vec<StrFence> = Vec::new();
    let mut admin_fences_rel: Vec<StrFence> = Vec::new();

    // 1. Pack attribute-shard leaf blocks.
    let mut start = 0usize;
    while start < attrs.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < attrs.len() && (end == start || approx < ROUTER_ATTR_BLOCK_TARGET_RAW) {
            approx += attrs[end].attr_norm.len().min(12) + 8;
            end += 1;
        }
        let raw = encode_attr_shard_block(&attrs[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        attr_fences_rel.push(StrFence {
            first_key: attrs[start].attr_norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 2. Pack global admin-place leaf blocks.
    let mut start = 0usize;
    while start < admins.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < admins.len() && (end == start || approx < ROUTER_ADMIN_BLOCK_TARGET_RAW) {
            approx += admins[end].name_norm.len().min(14) + admins[end].display_name.len().min(20) + 14;
            end += 1;
        }
        let raw = encode_router_admin_block(&admins[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        admin_fences_rel.push(StrFence {
            first_key: admins[start].name_norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 3. Encode Root Block in a single deterministic pass (all fences are encoded relative to
    //    `data_base`, so the encoded root bytes are mathematically invariant to `data_base`).
    let root = RouterRoot {
        version: 2,
        compression,
        shards: shards.clone(),
        attr_fences: attr_fences_rel.clone(),
        admin_fences: admin_fences_rel.clone(),
        postal_prefixes: Vec::new(),
        top_admins: Vec::new(),
    };
    let root_raw = root.encode_versioned(2, 0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = RouterHeader {
        version: 2,
        compression,
        flags: 0,
        shard_count: shards.len() as u16,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: root_comp.len() as u64,
        root_raw_len,
        total_attrs: attrs.len() as u64,
        total_admins: admins.len() as u64,
        created_unix: now_unix(),
    };

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut w = BufWriter::new(File::create(&tmp)?);
        w.write_all(&header.to_bytes())?;
        w.write_all(&root_comp)?;
        w.write_all(&data_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp, out_path)?;

    let file_bytes = HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64;
    Ok(RouterWriteStats {
        file_bytes,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        attr_blocks: attr_fences_rel.len(),
        admin_blocks: admin_fences_rel.len(),
        total_attrs: attrs.len() as u64,
        total_admins: admins.len() as u64,
    })
}

/// Write a next-generation TXG v3 router (`TXGR\x03`) with:
/// - Variable `u16` `ShardSet` (lifting the 128-shard ceiling to 65,535 shards)
/// - Inline top-3 `(shard_id, pop_q8)` prominence hints per `AttrShardRow` (eliminating 15-20 wasted
///   `ADMIN` range fetches per address query!)
/// - Boot-resident `top_admins` (top 4,000 global countries/regions/cities for 0-RTT routing)
/// - Boot-resident `postal_prefixes` (3-char unambiguous postal prefix -> shard map for 0-RTT routing)
pub fn write_router_txg_v3(
    out_path: &Path,
    shards: Vec<ShardCatalogEntry>,
    mut attrs: Vec<AttrShardRow>,
    mut admins: Vec<RouterAdminRow>,
    compression: Compression,
) -> Result<RouterWriteStats> {
    attrs.sort_by(|a, b| a.attr_norm.cmp(&b.attr_norm));
    admins.sort_by(|a, b| {
        a.name_norm
            .cmp(&b.name_norm)
            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
    });

    // Populate inline `top_shards` on `AttrShardRow` from `admins` when not already set,
    // so multi-shard place attributes (countries, states, cities, boroughs, neighbourhoods,
    // major campuses/airports, and landmarks) carry inline prominence directly inside `ATTR` blocks!
    let mut admin_prom_map: HashMap<&str, Vec<(u16, u8, u8)>> = HashMap::new();
    for a in &admins {
        if matches!(a.layer, 0..=6 | 8 | 10) {
            let entry = admin_prom_map.entry(a.name_norm.as_str()).or_default();
            if let Some(ex) = entry.iter_mut().find(|x| x.0 == a.shard_idx) {
                if a.pop_q8 > ex.1 || (a.pop_q8 == ex.1 && a.layer < ex.2) {
                    *ex = (a.shard_idx, a.pop_q8, a.layer);
                }
            } else {
                entry.push((a.shard_idx, a.pop_q8, a.layer));
            }
        }
    }
    for row in &mut attrs {
        if row.shard_set.is_empty() && row.shard_mask != 0 {
            row.shard_set = crate::v3::ShardSet::from_mask(row.shard_mask);
        }
        if row.top_shards.is_empty() && row.shard_set.len() > 1 {
            if let Some(cands) = admin_prom_map.get(row.attr_norm.as_str()) {
                let mut filtered: Vec<(u16, u8, u8)> = cands
                    .iter()
                    .copied()
                    .filter(|&(sid, _, _)| row.shard_set.contains(sid))
                    .collect();
                if !filtered.is_empty() {
                    filtered.sort_by(|a, b| {
                        b.1.cmp(&a.1)
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    // Only attach inline hints when there's genuine prominence contrast or <= 6 shards.
                    let top_p = filtered[0].1;
                    let tail_p = filtered.last().map(|x| x.1).unwrap_or(0);
                    if filtered.len() <= 6 || top_p > tail_p.saturating_add(6) {
                        row.top_shards = filtered
                            .into_iter()
                            .take(3)
                            .map(|(sid, pop, _)| (sid, pop))
                            .collect();
                    }
                }
            }
        }
    }

    // Build boot-resident `postal_prefixes` (unambiguous 3-char prefixes pointing to <= 4 shards).
    let mut pref_shards: HashMap<String, Vec<u16>> = HashMap::new();
    for row in &attrs {
        let s = row.attr_norm.as_str();
        let is_postal_key = (s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit()))
            || ((5..=7).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_alphanumeric())
                && s.bytes().any(|b| b.is_ascii_digit())
                && s.bytes().any(|b| b.is_ascii_alphabetic()));
        if is_postal_key && s.len() >= 3 {
            let pref = s[..3].to_string();
            let entry = pref_shards.entry(pref).or_default();
            if entry.len() <= 4 {
                for sid in row.shard_set.iter() {
                    if !entry.contains(&sid) {
                        entry.push(sid);
                        if entry.len() > 4 {
                            break;
                        }
                    }
                }
            }
        }
    }
    let mut postal_prefixes: Vec<(String, Vec<u16>)> = pref_shards
        .into_iter()
        .filter_map(|(k, mut sids)| {
            sids.sort_unstable();
            (!sids.is_empty() && sids.len() <= 3).then_some((k, sids))
        })
        .collect();
    postal_prefixes.sort_by(|a, b| a.0.cmp(&b.0));

    // Build boot-resident `top_admins` (top global countries/regions/major cities for 0-RTT routing).
    let mut boot_admins: Vec<RouterAdminRow> = admins
        .iter()
        .filter(|a| a.layer <= 3 && (a.layer <= 1 || a.pop_q8 >= 175))
        .cloned()
        .collect();
    boot_admins.sort_by(|a, b| {
        b.pop_q8
            .cmp(&a.pop_q8)
            .then_with(|| a.layer.cmp(&b.layer))
            .then_with(|| a.name_norm.cmp(&b.name_norm))
    });
    boot_admins.truncate(ROUTER_BOOT_TOP_ADMINS_MAX);
    boot_admins.sort_by(|a, b| {
        a.name_norm
            .cmp(&b.name_norm)
            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
    });

    let mut data_buf: Vec<u8> = Vec::with_capacity(4 * 1024 * 1024);
    let mut attr_fences_rel: Vec<StrFence> = Vec::new();
    let mut admin_fences_rel: Vec<StrFence> = Vec::new();

    // 1. Pack attribute-shard leaf blocks (TXR3 variable u16 + inline top-3 prominence).
    let mut start = 0usize;
    while start < attrs.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < attrs.len() && (end == start || approx < ROUTER_ATTR_BLOCK_TARGET_RAW) {
            approx += attrs[end].attr_norm.len().min(12)
                + attrs[end].shard_set.len().min(8) * 2
                + attrs[end].top_shards.len() * 3
                + 8;
            end += 1;
        }
        let raw = encode_attr_shard_block_v3(&attrs[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        attr_fences_rel.push(StrFence {
            first_key: attrs[start].attr_norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 2. Pack global admin-place leaf blocks (TXR3 u16 shard_idx).
    let mut start = 0usize;
    while start < admins.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < admins.len() && (end == start || approx < ROUTER_ADMIN_BLOCK_TARGET_RAW) {
            approx +=
                admins[end].name_norm.len().min(14) + admins[end].display_name.len().min(20) + 15;
            end += 1;
        }
        let raw = encode_router_admin_block_v3(&admins[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        admin_fences_rel.push(StrFence {
            first_key: admins[start].name_norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    let root = RouterRoot {
        version: 3,
        compression,
        shards: shards.clone(),
        attr_fences: attr_fences_rel.clone(),
        admin_fences: admin_fences_rel.clone(),
        postal_prefixes,
        top_admins: boot_admins,
    };
    let root_raw = root.encode_versioned(3, 0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = RouterHeader {
        version: 3,
        compression,
        flags: 0,
        shard_count: shards.len() as u16,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: root_comp.len() as u64,
        root_raw_len,
        total_attrs: attrs.len() as u64,
        total_admins: admins.len() as u64,
        created_unix: now_unix(),
    };

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut w = BufWriter::new(File::create(&tmp)?);
        w.write_all(&header.to_bytes())?;
        w.write_all(&root_comp)?;
        w.write_all(&data_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp, out_path)?;

    let file_bytes = HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64;
    Ok(RouterWriteStats {
        file_bytes,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        attr_blocks: attr_fences_rel.len(),
        admin_blocks: admin_fences_rel.len(),
        total_attrs: attrs.len() as u64,
        total_admins: admins.len() as u64,
    })
}

// ---------------------------------------------------------------------------
// Shard Archive Writer (`<shard>.txg`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ShardInputEntity {
    pub orig_entity_id: i64,
    pub layer: u8,
    pub source: u8,
    pub popularity: f64,
    pub lat: f64,
    pub lon: f64,
    pub name: String,
    pub geometry: Option<Geometry<f64>>,
}

#[derive(Clone, Debug)]
pub struct ShardInputAttr {
    pub norm: String,
    pub idf: f64,
    pub footprint: S2Footprint,
    /// `(s2_cell_id, orig_entity_id)` pairs from `attr_entity_cells`.
    pub postings: Vec<(u64, i64)>,
}

#[derive(Clone, Debug)]
pub struct ShardInputAddr {
    pub orig_street_id: i64,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub is_parcel: bool,
    pub apn: String,
}

#[derive(Clone, Debug)]
pub struct ShardWriteStats {
    pub shard_id: String,
    pub file_bytes: u64,
    pub root_comp_bytes: u64,
    pub root_raw_bytes: u64,
    pub root_end_offset: u32,
    pub entity_count: u32,
    pub address_count: u64,
    pub attr_count: u64,
    pub attr_blocks: usize,
    pub post_blocks: usize,
    pub ent_blocks: usize,
    pub addr_blocks: usize,
    pub admin_blocks: usize,
    pub macro_admin_comp_bytes: u32,
}

pub fn write_shard_txg(
    out_path: &Path,
    shard_id: &str,
    mut entities: Vec<ShardInputEntity>,
    attrs: Vec<ShardInputAttr>,
    addrs: Vec<ShardInputAddr>,
    compression: Compression,
) -> Result<ShardWriteStats> {
    // 1. Assign dense Hilbert IDs ordered by `(s2_cell_l30, layer, orig_entity_id)`.
    let mut order: Vec<(u64, u8, i64, usize)> = entities
        .iter()
        .enumerate()
        .map(|(idx, e)| (s2_cell_l30(e.lat, e.lon), e.layer, e.orig_entity_id, idx))
        .collect();
    order.sort_unstable();

    let mut sorted_entities: Vec<ShardInputEntity> = Vec::with_capacity(entities.len());
    let mut orig_to_hilbert: HashMap<i64, u32> = HashMap::with_capacity(entities.len());
    let mut ordered_cells: Vec<u64> = Vec::with_capacity(entities.len());

    // Move entities into Hilbert order without cloning geometries.
    let mut slots: Vec<Option<ShardInputEntity>> = entities.drain(..).map(Some).collect();
    for (new_hid, (cell, _, orig_id, old_idx)) in order.into_iter().enumerate() {
        let e = slots[old_idx].take().unwrap();
        orig_to_hilbert.insert(orig_id, new_hid as u32);
        ordered_cells.push(cell);
        sorted_entities.push(e);
    }

    let (mut min_lat, mut max_lat) = (90.0_f64, -90.0_f64);
    let (mut min_lon, mut max_lon) = (180.0_f64, -180.0_f64);
    for e in &sorted_entities {
        if e.lat.is_finite() && e.lon.is_finite() {
            min_lat = min_lat.min(e.lat);
            max_lat = max_lat.max(e.lat);
            min_lon = min_lon.min(e.lon);
            max_lon = max_lon.max(e.lon);
        }
    }
    if min_lat > max_lat {
        min_lat = 0.0;
        max_lat = 0.0;
        min_lon = 0.0;
        max_lon = 0.0;
    }

    // 2. Remap addresses to `street_hilbert_id` & mark streets having addresses.
    let mut has_addr = vec![false; sorted_entities.len()];
    let mut mapped_addrs: Vec<TxgAddr> = Vec::with_capacity(addrs.len());
    for a in addrs {
        if let Some(&shid) = orig_to_hilbert.get(&a.orig_street_id) {
            has_addr[shid as usize] = true;
            let hn_key = hn_sort_key(&a.housenumber);
            mapped_addrs.push(TxgAddr {
                street_hilbert_id: shid,
                hn_key,
                housenumber: a.housenumber,
                lat: a.lat,
                lon: a.lon,
                postcode: a.postcode,
                is_parcel: a.is_parcel,
                apn: a.apn,
                locality_override: NO_ADMIN,
            });
        }
    }
    // Sort addresses by `(street_hilbert_id, hn_key, is_parcel desc)` and deduplicate exact duplicates
    // (preferring parcel entries over plain address entries for the same street + house number).
    mapped_addrs.sort_by(|a, b| {
        a.street_hilbert_id
            .cmp(&b.street_hilbert_id)
            .then_with(|| a.hn_key.cmp(&b.hn_key))
            .then_with(|| a.housenumber.cmp(&b.housenumber))
            .then_with(|| b.is_parcel.cmp(&a.is_parcel))
    });
    mapped_addrs.dedup_by(|a, b| {
        a.street_hilbert_id == b.street_hilbert_id && a.housenumber.eq_ignore_ascii_case(&b.housenumber)
    });

    // 3. Collect ADMIN_MACRO (Country=0, Region=1, County=2, Locality=3) so every city/county/state
    //    boundary is cached once per shard and never starved by 500k+ micro-postcodes in ADMIN Local!
    //    Keep Macrohood=4, Neighbourhood=5, PostalCode=7 in Hilbert-sorted ADMIN Local blocks.
    let mut macro_admins: Vec<TxgAdmin> = Vec::new();
    let mut local_admins: Vec<TxgAdmin> = Vec::new();
    for (hid, e) in sorted_entities.iter().enumerate() {
        let cell = ordered_cells[hid];
        let pop_q8 = (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8;
        match e.layer {
            0..=3 => {
                macro_admins.push(TxgAdmin {
                    s2_cell: cell,
                    layer: e.layer,
                    pop_q8,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    geometry: e.geometry.clone(),
                });
            }
            4 | 5 | 7 => {
                local_admins.push(TxgAdmin {
                    s2_cell: cell,
                    layer: e.layer,
                    pop_q8,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    geometry: e.geometry.clone(),
                });
            }
            _ => {}
        }
    }

    // 3b. TXG v2: Precompute exact full-resolution PIP parent admin indices (`[country, region,
    //     county, locality]`) for every entity and cross-border locality overrides for rooftops
    //     ONCE at pack time before polygon simplification!
    let pip_index = MacroPipIndex::build(&macro_admins, min_lat, max_lat, min_lon, max_lon);
    let ent_parents: Vec<[u32; 4]> = sorted_entities
        .iter()
        .map(|e| pip_index.resolve_parents(e.lat, e.lon))
        .collect();
    for a in &mut mapped_addrs {
        let street_loc = ent_parents[a.street_hilbert_id as usize][3];
        if street_loc != NO_ADMIN && pip_index.contains_macro(street_loc, a.lat, a.lon) {
            continue;
        }
        let addr_loc = pip_index.resolve_locality(a.lat, a.lon);
        if addr_loc != NO_ADMIN && addr_loc != street_loc {
            a.locality_override = addr_loc;
        }
    }

    let mut data_buf: Vec<u8> = Vec::with_capacity(8 * 1024 * 1024);

    // 4. Write Section 2 (`POST` spill blocks) & prepare sorted `AttrRow`s.
    let mut post_blocks_rel: Vec<PostBlockMeta> = Vec::new();
    let mut sorted_attrs: Vec<ShardInputAttr> = attrs;
    sorted_attrs.sort_by(|a, b| a.norm.cmp(&b.norm));

    let mut attr_rows: Vec<AttrRow> = Vec::with_capacity(sorted_attrs.len());
    for a in sorted_attrs {
        let mut pairs: Vec<(u64, u32)> = a
            .postings
            .into_iter()
            .filter_map(|(cell, orig_id)| orig_to_hilbert.get(&orig_id).map(|&hid| (cell, hid)))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        if pairs.is_empty() {
            continue;
        }
        let mut uniq_hids: Vec<u32> = pairs.iter().map(|&(_, h)| h).collect();
        uniq_hids.sort_unstable();
        uniq_hids.dedup();
        let entity_count = uniq_hids.len() as u32;
        let idf_q8 = (a.idf * 10.0).round().clamp(0.0, 255.0) as u8;

        let postings = if pairs.len() <= INLINE_POSTING_MAX {
            AttrPostings::Inline(pairs)
        } else {
            let first_block = post_blocks_rel.len() as u32;
            let mut block_count = 0u16;
            for chunk in pairs.chunks(SHARD_POST_BLOCK_TARGET_PAIRS) {
                let raw = encode_post_block(chunk);
                let comp = compress_block(&raw, compression)?;
                let rel_off = data_buf.len() as u64;
                data_buf.extend_from_slice(&comp);
                post_blocks_rel.push(PostBlockMeta {
                    first_s2_cell: chunk[0].0,
                    last_s2_cell: chunk[chunk.len() - 1].0,
                    block: BlockRef {
                        offset: rel_off,
                        comp_len: comp.len() as u32,
                        raw_len: raw.len() as u32,
                    },
                });
                block_count = block_count.saturating_add(1);
            }
            AttrPostings::Spilled {
                first_block,
                block_count,
            }
        };

        attr_rows.push(AttrRow {
            norm: a.norm,
            idf_q8,
            entity_count,
            footprint: a.footprint,
            postings,
        });
    }

    // 5. Write Section 1 (`ATTR` leaf blocks).
    let mut attr_fences_rel: Vec<StrFence> = Vec::new();
    let mut start = 0usize;
    while start < attr_rows.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < attr_rows.len() && (end == start || approx < SHARD_ATTR_BLOCK_TARGET_RAW) {
            let r = &attr_rows[end];
            let p_est = match &r.postings {
                AttrPostings::Inline(v) => v.len() * 8,
                AttrPostings::Spilled { .. } => 8,
                AttrPostings::SpilledPages(p) => p.len() * 24,
            };
            approx += r.norm.len().min(14) + r.footprint.cells().len() * 6 + p_est + 12;
            end += 1;
        }
        let raw = encode_attr_block(&attr_rows[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        attr_fences_rel.push(StrFence {
            first_key: attr_rows[start].norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 6. Write Section 3 (`ENTS` Hilbert blocks).
    let mut ent_fences_rel: Vec<EntFence> = Vec::new();
    let mut start = 0usize;
    while start < sorted_entities.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < sorted_entities.len() && (end == start || approx < SHARD_ENT_BLOCK_TARGET_RAW) {
            let e = &sorted_entities[end];
            let line_est = match e.geometry {
                Some(Geometry::LineString(_) | Geometry::MultiLineString(_)) => 80,
                _ => 0,
            };
            approx += e.name.len() + line_est + 22;
            end += 1;
        }
        let block_ents: Vec<TxgEntity> = (start..end)
            .map(|i| {
                let e = &sorted_entities[i];
                let flags = if has_addr[i] { ENT_FLAG_HAS_ADDRS } else { 0 };
                TxgEntity {
                    hilbert_id: i as u32,
                    s2_cell: ordered_cells[i],
                    layer: e.layer,
                    source: e.source,
                    pop_q8: (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                    flags,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    polyline: Vec::new(),
                    polyline_breaks: Vec::new(),
                    parent_admins: ent_parents[i],
                }
            })
            .collect();
        let raw_geoms: Vec<Option<&Geometry<f64>>> =
            (start..end).map(|i| sorted_entities[i].geometry.as_ref()).collect();
        let raw = encode_ent_block(&block_ents, &raw_geoms);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        ent_fences_rel.push(EntFence {
            first_hilbert_id: start as u32,
            first_s2_cell: ordered_cells[start],
            last_s2_cell: ordered_cells[end - 1],
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 7. Write Section 4 (`ADDR` blocks).
    let mut addr_fences_rel: Vec<AddrFence> = Vec::new();
    let mut start = 0usize;
    while start < mapped_addrs.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < mapped_addrs.len() && (end == start || approx < SHARD_ADDR_BLOCK_TARGET_RAW) {
            let a = &mapped_addrs[end];
            approx += a.housenumber.len() + if a.is_parcel { a.apn.len() + 2 } else { 0 } + 10;
            end += 1;
        }
        let raw = encode_addr_block(&mapped_addrs[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        addr_fences_rel.push(AddrFence {
            first_street_id: mapped_addrs[start].street_hilbert_id,
            first_hn_key: mapped_addrs[start].hn_key,
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 8. Write Section 5 (`ADMIN_MACRO` + `ADMIN` Local blocks).
    let macro_raw = encode_admin_block(&macro_admins, 4, 48);
    let macro_comp = compress_block(&macro_raw, compression)?;
    let macro_rel = BlockRef {
        offset: data_buf.len() as u64,
        comp_len: macro_comp.len() as u32,
        raw_len: macro_raw.len() as u32,
    };
    data_buf.extend_from_slice(&macro_comp);

    let mut admin_fences_rel: Vec<AdminFence> = Vec::new();
    let mut start = 0usize;
    while start < local_admins.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < local_admins.len() && (end == start || approx < SHARD_ADMIN_BLOCK_TARGET_RAW) {
            let a = &local_admins[end];
            let poly_est = if a.geometry.is_some() { 180 } else { 0 };
            approx += a.name.len() + poly_est + 20;
            end += 1;
        }
        let raw = encode_admin_block(&local_admins[start..end], 4, 64);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        admin_fences_rel.push(AdminFence {
            first_s2_cell: local_admins[start].s2_cell,
            last_s2_cell: local_admins[end - 1].s2_cell,
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 9. Encode ShardRoot in a single deterministic pass (all fences & `macro_admin_block`
    //    are encoded relative to `data_base`, eliminating any fixed-point oscillation!).
    let root = ShardRoot {
        version: 2,
        compression,
        shard_id: shard_id.to_string(),
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        macro_admin_block: macro_rel,
        admin_names_block: BlockRef::default(),
        attr_fences: attr_fences_rel.clone(),
        post_blocks: post_blocks_rel.clone(),
        ent_fences: ent_fences_rel.clone(),
        addr_fences: addr_fences_rel.clone(),
        admin_fences: admin_fences_rel.clone(),
        rgeo_fences: Vec::new(),
        poi_fences: Vec::new(),
    };
    let root_raw = root.encode_versioned(2, 0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = ShardHeader {
        version: 2,
        compression,
        flags: 0,
        entity_count: sorted_entities.len() as u32,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: root_comp.len() as u64,
        root_raw_len,
        address_count: mapped_addrs.len() as u64,
        attr_count: attr_rows.len() as u64,
        created_unix: now_unix(),
    };

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut w = BufWriter::new(File::create(&tmp)?);
        w.write_all(&header.to_bytes())?;
        w.write_all(&root_comp)?;
        w.write_all(&data_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp, out_path)?;

    let file_bytes = HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64;
    Ok(ShardWriteStats {
        shard_id: shard_id.to_string(),
        file_bytes,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        root_end_offset: (HEADER_SIZE + root_comp.len()) as u32,
        entity_count: sorted_entities.len() as u32,
        address_count: mapped_addrs.len() as u64,
        attr_count: attr_rows.len() as u64,
        attr_blocks: attr_fences_rel.len(),
        post_blocks: post_blocks_rel.len(),
        ent_blocks: ent_fences_rel.len(),
        addr_blocks: addr_fences_rel.len(),
        admin_blocks: admin_fences_rel.len(),
        macro_admin_comp_bytes: macro_rel.comp_len,
    })
}

/// Write a next-generation TXG v3 shard (`TXGS\x03`) with:
/// - **Zero `POST_dir` in `ShardRoot`** (`INLINE_POSTING_MAX_V3 = 64` + bucketed 20 KiB `POST` pages)
/// - **Contiguous `ADMIN_NAMES` immediately after `ShardRoot`** (eliminates 207–623 KiB `ADMIN_MACRO`
///   fetch on every cold forward query; loaded inside the exact same `0..shard_root_end` probe!)
/// - **SoA columnar `ENTS` (with multi-segment polylines!) and `ADDR` blocks**
/// - **Hilbert `RGEO` spatial reverse tiles** for 1-RTT rooftop/street reverse geocoding
/// - Supports `Compression::Deflate` (CDN/browser) AND `Compression::Lz4` (local NVMe `mmap`)!
pub fn write_shard_txg_v3(
    out_path: &Path,
    shard_id: &str,
    mut entities: Vec<ShardInputEntity>,
    attrs: Vec<ShardInputAttr>,
    addrs: Vec<ShardInputAddr>,
    compression: Compression,
) -> Result<ShardWriteStats> {
    let _ = decode_admin_names_block; // ensure symbol stays linked
    // 1. Assign dense Hilbert IDs ordered by `(s2_cell_l30, layer, orig_entity_id)`.
    let mut order: Vec<(u64, u8, i64, usize)> = entities
        .iter()
        .enumerate()
        .map(|(idx, e)| (s2_cell_l30(e.lat, e.lon), e.layer, e.orig_entity_id, idx))
        .collect();
    order.sort_unstable();

    let mut sorted_entities: Vec<ShardInputEntity> = Vec::with_capacity(entities.len());
    let mut orig_to_hilbert: HashMap<i64, u32> = HashMap::with_capacity(entities.len());
    let mut ordered_cells: Vec<u64> = Vec::with_capacity(entities.len());

    let mut slots: Vec<Option<ShardInputEntity>> = entities.drain(..).map(Some).collect();
    for (new_hid, (cell, _, orig_id, old_idx)) in order.into_iter().enumerate() {
        let e = slots[old_idx].take().unwrap();
        orig_to_hilbert.insert(orig_id, new_hid as u32);
        ordered_cells.push(cell);
        sorted_entities.push(e);
    }

    let (mut min_lat, mut max_lat) = (90.0_f64, -90.0_f64);
    let (mut min_lon, mut max_lon) = (180.0_f64, -180.0_f64);
    for e in &sorted_entities {
        if e.lat.is_finite() && e.lon.is_finite() {
            min_lat = min_lat.min(e.lat);
            max_lat = max_lat.max(e.lat);
            min_lon = min_lon.min(e.lon);
            max_lon = max_lon.max(e.lon);
        }
    }
    if min_lat > max_lat {
        min_lat = 0.0;
        max_lat = 0.0;
        min_lon = 0.0;
        max_lon = 0.0;
    }

    // 2. Remap addresses to `street_hilbert_id` & mark streets having addresses.
    let mut has_addr = vec![false; sorted_entities.len()];
    let mut mapped_addrs: Vec<TxgAddr> = Vec::with_capacity(addrs.len());
    for a in addrs {
        if let Some(&shid) = orig_to_hilbert.get(&a.orig_street_id) {
            has_addr[shid as usize] = true;
            let hn_key = hn_sort_key(&a.housenumber);
            mapped_addrs.push(TxgAddr {
                street_hilbert_id: shid,
                hn_key,
                housenumber: a.housenumber,
                lat: a.lat,
                lon: a.lon,
                postcode: a.postcode,
                is_parcel: a.is_parcel,
                apn: a.apn,
                locality_override: NO_ADMIN,
            });
        }
    }
    mapped_addrs.sort_by(|a, b| {
        a.street_hilbert_id
            .cmp(&b.street_hilbert_id)
            .then_with(|| a.hn_key.cmp(&b.hn_key))
            .then_with(|| a.housenumber.cmp(&b.housenumber))
            .then_with(|| b.is_parcel.cmp(&a.is_parcel))
    });
    mapped_addrs.dedup_by(|a, b| {
        a.street_hilbert_id == b.street_hilbert_id
            && a.housenumber.eq_ignore_ascii_case(&b.housenumber)
    });

    // 3. Collect ADMIN_MACRO (Country=0, Region=1, County=2, Locality=3) + ADMIN Local.
    let mut macro_admins: Vec<TxgAdmin> = Vec::new();
    let mut local_admins: Vec<TxgAdmin> = Vec::new();
    for (hid, e) in sorted_entities.iter().enumerate() {
        let cell = ordered_cells[hid];
        let pop_q8 = (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8;
        match e.layer {
            0..=3 => {
                macro_admins.push(TxgAdmin {
                    s2_cell: cell,
                    layer: e.layer,
                    pop_q8,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    geometry: e.geometry.clone(),
                });
            }
            4 | 5 | 7 => {
                local_admins.push(TxgAdmin {
                    s2_cell: cell,
                    layer: e.layer,
                    pop_q8,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    geometry: e.geometry.clone(),
                });
            }
            _ => {}
        }
    }

    // 3b. Precompute exact full-resolution PIP parent admin indices & cross-border locality overrides.
    let pip_index = MacroPipIndex::build(&macro_admins, min_lat, max_lat, min_lon, max_lon);
    let ent_parents: Vec<[u32; 4]> = sorted_entities
        .iter()
        .map(|e| pip_index.resolve_parents(e.lat, e.lon))
        .collect();
    for a in &mut mapped_addrs {
        let street_loc = ent_parents[a.street_hilbert_id as usize][3];
        if street_loc != NO_ADMIN && pip_index.contains_macro(street_loc, a.lat, a.lon) {
            continue;
        }
        let addr_loc = pip_index.resolve_locality(a.lat, a.lon);
        if addr_loc != NO_ADMIN && addr_loc != street_loc {
            a.locality_override = addr_loc;
        }
    }

    let mut data_buf: Vec<u8> = Vec::with_capacity(8 * 1024 * 1024);

    // 4. Write TXS3 `ADMIN_NAMES` FIRST at offset 0 of `data_buf` (contiguous after `ShardRoot`!).
    let admin_names_entries: Vec<AdminNameEntry> = macro_admins
        .iter()
        .map(|a| AdminNameEntry {
            layer: a.layer,
            pop_q8: a.pop_q8,
            name: a.name.clone(),
        })
        .collect();
    let admin_names_raw = encode_admin_names_block(&admin_names_entries);
    let admin_names_comp = compress_block(&admin_names_raw, compression)?;
    let admin_names_rel = BlockRef {
        offset: data_buf.len() as u64,
        comp_len: admin_names_comp.len() as u32,
        raw_len: admin_names_raw.len() as u32,
    };
    data_buf.extend_from_slice(&admin_names_comp);

    // 5. Write bucketed `POST` pages (ZERO `POST_dir` in `ShardRoot`!) & build `AttrRow`s.
    let mut sorted_attrs: Vec<ShardInputAttr> = attrs;
    sorted_attrs.sort_by(|a, b| a.norm.cmp(&b.norm));

    let mut attr_rows: Vec<AttrRow> = Vec::with_capacity(sorted_attrs.len());
    let mut pending_lists: Vec<Vec<(u64, u32)>> = Vec::new();
    let mut pending_refs: Vec<(usize, usize)> = Vec::new(); // (attr_row_idx, page_vec_idx)
    let mut pending_approx_bytes = 0usize;
    let mut post_pages_written = 0usize;

    let flush_post_page = |lists: &mut Vec<Vec<(u64, u32)>>,
                           refs: &mut Vec<(usize, usize)>,
                           approx_bytes: &mut usize,
                           attr_rows: &mut [AttrRow],
                           data_buf: &mut Vec<u8>,
                           pages_cnt: &mut usize|
     -> Result<()> {
        if lists.is_empty() {
            return Ok(());
        }
        let raw = encode_post_page_v3(lists);
        let comp = compress_block(&raw, compression)?;
        let bref = BlockRef {
            offset: data_buf.len() as u64,
            comp_len: comp.len() as u32,
            raw_len: raw.len() as u32,
        };
        data_buf.extend_from_slice(&comp);
        for (sub_idx, &(row_idx, slot_idx)) in refs.iter().enumerate() {
            if let AttrPostings::SpilledPages(ref mut pages) = attr_rows[row_idx].postings {
                pages[slot_idx].page = bref;
                pages[slot_idx].sub_idx = sub_idx as u16;
            }
        }
        lists.clear();
        refs.clear();
        *approx_bytes = 0;
        *pages_cnt += 1;
        Ok(())
    };

    for a in sorted_attrs {
        let mut pairs: Vec<(u64, u32)> = a
            .postings
            .into_iter()
            .filter_map(|(cell, orig_id)| orig_to_hilbert.get(&orig_id).map(|&hid| (cell, hid)))
            .collect();
        pairs.sort_unstable();
        pairs.dedup();
        if pairs.is_empty() {
            continue;
        }
        let mut uniq_hids: Vec<u32> = pairs.iter().map(|&(_, h)| h).collect();
        uniq_hids.sort_unstable();
        uniq_hids.dedup();
        let entity_count = uniq_hids.len() as u32;
        let idf_q8 = (a.idf * 10.0).round().clamp(0.0, 255.0) as u8;

        if pairs.len() <= INLINE_POSTING_MAX_V3 {
            attr_rows.push(AttrRow {
                norm: a.norm,
                idf_q8,
                entity_count,
                footprint: a.footprint,
                postings: AttrPostings::Inline(pairs),
            });
            continue;
        }

        let row_idx = attr_rows.len();
        let mut page_refs: Vec<SpilledPostPageRef> = Vec::new();
        let chunks: Vec<Vec<(u64, u32)>> = pairs
            .chunks(SHARD_POST_BLOCK_TARGET_PAIRS)
            .map(|c| c.to_vec())
            .collect();
        for chunk in &chunks {
            page_refs.push(SpilledPostPageRef {
                first_s2_cell: chunk[0].0,
                last_s2_cell: chunk[chunk.len() - 1].0,
                page: BlockRef::default(),
                sub_idx: 0,
            });
        }
        attr_rows.push(AttrRow {
            norm: a.norm,
            idf_q8,
            entity_count,
            footprint: a.footprint,
            postings: AttrPostings::SpilledPages(page_refs),
        });

        for (slot_idx, chunk) in chunks.into_iter().enumerate() {
            let chunk_bytes = chunk.len() * 12;
            if chunk_bytes >= SHARD_POST_PAGE_TARGET_RAW / 2 {
                // Dedicated single-list page for large posting chunks.
                let raw = encode_post_page_v3(std::slice::from_ref(&chunk));
                let comp = compress_block(&raw, compression)?;
                let bref = BlockRef {
                    offset: data_buf.len() as u64,
                    comp_len: comp.len() as u32,
                    raw_len: raw.len() as u32,
                };
                data_buf.extend_from_slice(&comp);
                if let AttrPostings::SpilledPages(ref mut pages) = attr_rows[row_idx].postings {
                    pages[slot_idx].page = bref;
                    pages[slot_idx].sub_idx = 0;
                }
                post_pages_written += 1;
            } else {
                if !pending_lists.is_empty()
                    && pending_approx_bytes + chunk_bytes > SHARD_POST_PAGE_TARGET_RAW
                {
                    flush_post_page(
                        &mut pending_lists,
                        &mut pending_refs,
                        &mut pending_approx_bytes,
                        &mut attr_rows,
                        &mut data_buf,
                        &mut post_pages_written,
                    )?;
                }
                pending_approx_bytes += chunk_bytes;
                pending_lists.push(chunk);
                pending_refs.push((row_idx, slot_idx));
                if pending_lists.len() >= 128 {
                    flush_post_page(
                        &mut pending_lists,
                        &mut pending_refs,
                        &mut pending_approx_bytes,
                        &mut attr_rows,
                        &mut data_buf,
                        &mut post_pages_written,
                    )?;
                }
            }
        }
    }
    flush_post_page(
        &mut pending_lists,
        &mut pending_refs,
        &mut pending_approx_bytes,
        &mut attr_rows,
        &mut data_buf,
        &mut post_pages_written,
    )?;

    // 6. Write Section 1 (`ATTR` v3 leaf blocks with relative `SpilledPages` offsets).
    let mut attr_fences_rel: Vec<StrFence> = Vec::new();
    let mut start = 0usize;
    while start < attr_rows.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < attr_rows.len() && (end == start || approx < SHARD_ATTR_BLOCK_TARGET_RAW) {
            let r = &attr_rows[end];
            let p_est = match &r.postings {
                AttrPostings::Inline(v) => v.len() * 8,
                AttrPostings::Spilled { .. } => 8,
                AttrPostings::SpilledPages(p) => p.len() * 24,
            };
            approx += r.norm.len().min(14) + r.footprint.cells().len() * 6 + p_est + 12;
            end += 1;
        }
        let raw = encode_attr_block_v3(&attr_rows[start..end], 0);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        attr_fences_rel.push(StrFence {
            first_key: attr_rows[start].norm.clone(),
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 7. Write Section 3 (SoA Columnar `ENTS` v3 Hilbert blocks with multi-segment polylines!).
    let mut ent_fences_rel: Vec<EntFence> = Vec::new();
    let mut start = 0usize;
    while start < sorted_entities.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < sorted_entities.len() && (end == start || approx < SHARD_ENT_BLOCK_TARGET_RAW) {
            let e = &sorted_entities[end];
            let line_est = match e.geometry {
                Some(Geometry::LineString(_) | Geometry::MultiLineString(_)) => 80,
                _ => 0,
            };
            approx += e.name.len() + line_est + 22;
            end += 1;
        }
        let block_ents: Vec<TxgEntity> = (start..end)
            .map(|i| {
                let e = &sorted_entities[i];
                let flags = if has_addr[i] { ENT_FLAG_HAS_ADDRS } else { 0 };
                TxgEntity {
                    hilbert_id: i as u32,
                    s2_cell: ordered_cells[i],
                    layer: e.layer,
                    source: e.source,
                    pop_q8: (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                    flags,
                    lat: e.lat,
                    lon: e.lon,
                    name: e.name.clone(),
                    polyline: Vec::new(),
                    polyline_breaks: Vec::new(),
                    parent_admins: ent_parents[i],
                }
            })
            .collect();
        let raw_geoms: Vec<Option<&Geometry<f64>>> = (start..end)
            .map(|i| sorted_entities[i].geometry.as_ref())
            .collect();
        let raw = encode_ent_block_v3(&block_ents, &raw_geoms);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        ent_fences_rel.push(EntFence {
            first_hilbert_id: start as u32,
            first_s2_cell: ordered_cells[start],
            last_s2_cell: ordered_cells[end - 1],
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 8. Write Section 4 (SoA Columnar `ADDR` v3 blocks).
    let mut addr_fences_rel: Vec<AddrFence> = Vec::new();
    let mut start = 0usize;
    while start < mapped_addrs.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < mapped_addrs.len() && (end == start || approx < SHARD_ADDR_BLOCK_TARGET_RAW) {
            let a = &mapped_addrs[end];
            approx += a.housenumber.len() + if a.is_parcel { a.apn.len() + 2 } else { 0 } + 10;
            end += 1;
        }
        let raw = encode_addr_block_v3(&mapped_addrs[start..end]);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        addr_fences_rel.push(AddrFence {
            first_street_id: mapped_addrs[start].street_hilbert_id,
            first_hn_key: mapped_addrs[start].hn_key,
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 9. Write Section 6 (TXS3 Hilbert `RGEO` Spatial Reverse Tiles for 1-RTT rooftop reverse!).
    let mut rgeo_fences_rel: Vec<RgeoFence> = Vec::new();
    if !mapped_addrs.is_empty() {
        let mut addr_cells: Vec<(u64, usize)> = mapped_addrs
            .iter()
            .enumerate()
            .map(|(idx, a)| (s2_cell_l30(a.lat, a.lon), idx))
            .collect();
        addr_cells.sort_unstable();

        let mut start = 0usize;
        while start < addr_cells.len() {
            let mut end = start;
            let mut approx = 0usize;
            while end < addr_cells.len() && (end == start || approx < SHARD_RGEO_TILE_TARGET_RAW) {
                let a = &mapped_addrs[addr_cells[end].1];
                approx += a.housenumber.len() + if a.is_parcel { a.apn.len() + 2 } else { 0 } + 24;
                end += 1;
            }
            let mut street_map: HashMap<u32, u16> = HashMap::new();
            let mut streets: Vec<RgeoStreet> = Vec::new();
            let mut tile_addrs: Vec<RgeoAddr> = Vec::with_capacity(end - start);
            for &(cell, idx) in &addr_cells[start..end] {
                let a = &mapped_addrs[idx];
                let sidx = *street_map.entry(a.street_hilbert_id).or_insert_with(|| {
                    let id = streets.len() as u16;
                    let se = &sorted_entities[a.street_hilbert_id as usize];
                    streets.push(RgeoStreet {
                        hilbert_id: a.street_hilbert_id,
                        pop_q8: (se.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                        name: se.name.clone(),
                        parent_admins: ent_parents[a.street_hilbert_id as usize],
                    });
                    id
                });
                tile_addrs.push(RgeoAddr {
                    s2_cell: cell,
                    street_idx: sidx,
                    lat: a.lat,
                    lon: a.lon,
                    housenumber: a.housenumber.clone(),
                    postcode: a.postcode.clone(),
                    is_parcel: a.is_parcel,
                    apn: a.apn.clone(),
                    locality_override: a.locality_override,
                });
            }
            let tile = RgeoTile {
                streets,
                addrs: tile_addrs,
            };
            let raw = encode_rgeo_tile(&tile);
            let comp = compress_block(&raw, compression)?;
            let rel_off = data_buf.len() as u64;
            data_buf.extend_from_slice(&comp);
            rgeo_fences_rel.push(RgeoFence {
                first_s2_cell: addr_cells[start].0,
                last_s2_cell: addr_cells[end - 1].0,
                block: BlockRef {
                    offset: rel_off,
                    comp_len: comp.len() as u32,
                    raw_len: raw.len() as u32,
                },
            });
            start = end;
        }
    }

    // 9b. Write Section 7 (TXS3 Hilbert `POIS` blocks: `LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE`
    //     only, zero polylines — 20-30x denser POI recall per HTTP Range byte!).
    let mut poi_fences_rel: Vec<PoiFence> = Vec::new();
    let poi_indices: Vec<usize> = sorted_entities
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e.layer, 8 | 10 | 11).then_some(i))
        .collect();
    if !poi_indices.is_empty() {
        let mut start = 0usize;
        while start < poi_indices.len() {
            let mut end = start;
            let mut approx = 0usize;
            while end < poi_indices.len() && (end == start || approx < SHARD_POI_BLOCK_TARGET_RAW) {
                let idx = poi_indices[end];
                approx += sorted_entities[idx].name.len() + 24;
                end += 1;
            }
            let block_pois: Vec<TxgEntity> = poi_indices[start..end]
                .iter()
                .map(|&i| {
                    let e = &sorted_entities[i];
                    TxgEntity {
                        hilbert_id: i as u32,
                        s2_cell: ordered_cells[i],
                        layer: e.layer,
                        source: e.source,
                        pop_q8: (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                        flags: 0,
                        lat: e.lat,
                        lon: e.lon,
                        name: e.name.clone(),
                        polyline: Vec::new(),
                        polyline_breaks: Vec::new(),
                        parent_admins: ent_parents[i],
                    }
                })
                .collect();
            let raw = encode_poi_block_v3(&block_pois);
            let comp = compress_block(&raw, compression)?;
            let rel_off = data_buf.len() as u64;
            data_buf.extend_from_slice(&comp);
            poi_fences_rel.push(PoiFence {
                first_s2_cell: ordered_cells[poi_indices[start]],
                last_s2_cell: ordered_cells[poi_indices[end - 1]],
                block: BlockRef {
                    offset: rel_off,
                    comp_len: comp.len() as u32,
                    raw_len: raw.len() as u32,
                },
            });
            start = end;
        }
    }

    // 10. Write Section 5 (Lazy `ADMIN_MACRO` polygons + `ADMIN` Local blocks at tail of file).
    let macro_raw = encode_admin_block(&macro_admins, 4, 48);
    let macro_comp = compress_block(&macro_raw, compression)?;
    let macro_rel = BlockRef {
        offset: data_buf.len() as u64,
        comp_len: macro_comp.len() as u32,
        raw_len: macro_raw.len() as u32,
    };
    data_buf.extend_from_slice(&macro_comp);

    let mut admin_fences_rel: Vec<AdminFence> = Vec::new();
    let mut start = 0usize;
    while start < local_admins.len() {
        let mut end = start;
        let mut approx = 0usize;
        while end < local_admins.len() && (end == start || approx < SHARD_ADMIN_BLOCK_TARGET_RAW) {
            let a = &local_admins[end];
            let poly_est = if a.geometry.is_some() { 180 } else { 0 };
            approx += a.name.len() + poly_est + 20;
            end += 1;
        }
        let raw = encode_admin_block(&local_admins[start..end], 4, 64);
        let comp = compress_block(&raw, compression)?;
        let rel_off = data_buf.len() as u64;
        data_buf.extend_from_slice(&comp);
        admin_fences_rel.push(AdminFence {
            first_s2_cell: local_admins[start].s2_cell,
            last_s2_cell: local_admins[end - 1].s2_cell,
            block: BlockRef {
                offset: rel_off,
                comp_len: comp.len() as u32,
                raw_len: raw.len() as u32,
            },
        });
        start = end;
    }

    // 11. Encode TXS3 ShardRoot in a single deterministic pass!
    let root = ShardRoot {
        version: 3,
        compression,
        shard_id: shard_id.to_string(),
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        macro_admin_block: macro_rel,
        admin_names_block: admin_names_rel,
        attr_fences: attr_fences_rel.clone(),
        post_blocks: Vec::new(), // ZERO POST_dir entries in TXS3!
        ent_fences: ent_fences_rel.clone(),
        addr_fences: addr_fences_rel.clone(),
        admin_fences: admin_fences_rel.clone(),
        rgeo_fences: rgeo_fences_rel,
        poi_fences: poi_fences_rel,
    };
    let root_raw = root.encode_versioned(3, 0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = ShardHeader {
        version: 3,
        compression,
        flags: 0,
        entity_count: sorted_entities.len() as u32,
        root_offset: HEADER_SIZE as u64,
        root_comp_len: root_comp.len() as u64,
        root_raw_len,
        address_count: mapped_addrs.len() as u64,
        attr_count: attr_rows.len() as u64,
        created_unix: now_unix(),
    };

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = out_path.with_extension("txg.tmp");
    {
        let mut w = BufWriter::new(File::create(&tmp)?);
        w.write_all(&header.to_bytes())?;
        w.write_all(&root_comp)?;
        w.write_all(&data_buf)?;
        w.flush()?;
    }
    std::fs::rename(&tmp, out_path)?;

    let file_bytes = HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64;
    // Include contiguous `admin_names_block` in `root_end_offset` so `ensure_shard` loads BOTH
    // `ShardRoot` AND `ADMIN_NAMES` in ONE single Range probe!
    let root_end_offset = (HEADER_SIZE + root_comp.len() + admin_names_rel.comp_len as usize) as u32;
    Ok(ShardWriteStats {
        shard_id: shard_id.to_string(),
        file_bytes,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        root_end_offset,
        entity_count: sorted_entities.len() as u32,
        address_count: mapped_addrs.len() as u64,
        attr_count: attr_rows.len() as u64,
        attr_blocks: attr_fences_rel.len(),
        post_blocks: post_pages_written,
        ent_blocks: ent_fences_rel.len(),
        addr_blocks: addr_fences_rel.len(),
        admin_blocks: admin_fences_rel.len(),
        macro_admin_comp_bytes: macro_rel.comp_len,
    })
}

// ---------------------------------------------------------------------------
// Build-Time Full-Resolution Admin PIP Grid Index (TXG v2)
// ---------------------------------------------------------------------------

const PIP_GRID_DIM: usize = 64;
const PIP_BORDER_SLIVER_M: f64 = 120.0;

struct SubPoly {
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    poly: Polygon<f64>,
}

struct PolyEntry {
    macro_idx: u32,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
    area: f64,
    total_verts: usize,
    sub_polys: Vec<SubPoly>,
}

impl PolyEntry {
    fn from_geom(macro_idx: u32, g: &Geometry<f64>) -> Option<Self> {
        let mut raw_polys: Vec<&Polygon<f64>> = Vec::new();
        match g {
            Geometry::Polygon(p) => raw_polys.push(p),
            Geometry::MultiPolygon(mp) => raw_polys.extend(mp.0.iter()),
            _ => return None,
        }
        let mut sub_polys = Vec::with_capacity(raw_polys.len());
        let (mut min_lat, mut max_lat) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_lon, mut max_lon) = (f64::INFINITY, f64::NEG_INFINITY);
        let mut total_verts = 0usize;
        for p in raw_polys {
            // Keep all city/county polygons 100% untouched full resolution; only simplify extreme
            // >1,500-vertex Arctic/fjord coastlines (~30 m tolerance) so pack-time PIP stays fast.
            let owned = if p.exterior().0.len() > 1_500 {
                p.simplify(&0.0003)
            } else {
                p.clone()
            };
            let Some(r) = owned.bounding_rect() else {
                continue;
            };
            total_verts += owned.exterior().0.len();
            min_lat = min_lat.min(r.min().y);
            max_lat = max_lat.max(r.max().y);
            min_lon = min_lon.min(r.min().x);
            max_lon = max_lon.max(r.max().x);
            sub_polys.push(SubPoly {
                min_lat: r.min().y,
                max_lat: r.max().y,
                min_lon: r.min().x,
                max_lon: r.max().x,
                poly: owned,
            });
        }
        if sub_polys.is_empty() {
            return None;
        }
        let area = (max_lon - min_lon).abs() * (max_lat - min_lat).abs();
        Some(Self {
            macro_idx,
            min_lat,
            max_lat,
            min_lon,
            max_lon,
            area,
            total_verts,
            sub_polys,
        })
    }

    #[inline]
    fn contains(&self, lat: f64, lon: f64) -> bool {
        if lat < self.min_lat || lat > self.max_lat || lon < self.min_lon || lon > self.max_lon {
            return false;
        }
        let pt = Point::new(lon, lat);
        for sp in &self.sub_polys {
            if lat >= sp.min_lat
                && lat <= sp.max_lat
                && lon >= sp.min_lon
                && lon <= sp.max_lon
                && sp.poly.contains(&pt)
            {
                return true;
            }
        }
        false
    }

    fn edge_dist_m(&self, lat: f64, lon: f64) -> f64 {
        let mut best = f64::INFINITY;
        for sp in &self.sub_polys {
            if lat >= sp.min_lat - 0.002
                && lat <= sp.max_lat + 0.002
                && lon >= sp.min_lon - 0.003
                && lon <= sp.max_lon + 0.003
            {
                let d = linestring_dist_m(lat, lon, sp.poly.exterior());
                if d < best {
                    best = d;
                }
            }
        }
        best
    }
}

struct MacroPipIndex<'a> {
    macros: &'a [TxgAdmin],
    min_lat: f64,
    min_lon: f64,
    lat_span: f64,
    lon_span: f64,
    polys: [Vec<PolyEntry>; 4],
    grid: [Vec<Vec<u32>>; 4],
    macro_to_poly: HashMap<u32, (usize, usize)>,
    point_locs: Vec<Vec<u32>>,
    county_to_loc: HashMap<u32, u32>,
    region_to_loc: HashMap<u32, u32>,
}

impl<'a> MacroPipIndex<'a> {
    fn build(
        macros: &'a [TxgAdmin],
        min_lat: f64,
        max_lat: f64,
        min_lon: f64,
        max_lon: f64,
    ) -> Self {
        let lat_span = (max_lat - min_lat).max(1e-4);
        let lon_span = (max_lon - min_lon).max(1e-4);
        let mut polys: [Vec<PolyEntry>; 4] = Default::default();
        let mut point_loc_indices: Vec<u32> = Vec::new();

        for (i, a) in macros.iter().enumerate() {
            let lyr = a.layer as usize;
            if lyr > 3 {
                continue;
            }
            if let Some(ref g) = a.geometry {
                if let Some(pe) = PolyEntry::from_geom(i as u32, g) {
                    polys[lyr].push(pe);
                    continue;
                }
            }
            if lyr == 3 {
                point_loc_indices.push(i as u32);
            }
        }

        let mut grid: [Vec<Vec<u32>>; 4] =
            std::array::from_fn(|_| vec![Vec::new(); PIP_GRID_DIM * PIP_GRID_DIM]);
        let mut macro_to_poly: HashMap<u32, (usize, usize)> = HashMap::new();
        for lyr in 0..4 {
            polys[lyr].sort_by(|a, b| a.area.total_cmp(&b.area));
            let pad = if lyr == 3 { 0.002 } else { 0.001 };
            for (pi, pe) in polys[lyr].iter().enumerate() {
                macro_to_poly.insert(pe.macro_idx, (lyr, pi));
                let y0 = cell_coord(pe.min_lat - pad, min_lat, lat_span);
                let y1 = cell_coord(pe.max_lat + pad, min_lat, lat_span);
                let x0 = cell_coord(pe.min_lon - pad, min_lon, lon_span);
                let x1 = cell_coord(pe.max_lon + pad, min_lon, lon_span);
                for y in y0..=y1 {
                    let row = y * PIP_GRID_DIM;
                    for x in x0..=x1 {
                        grid[lyr][row + x].push(pi as u32);
                    }
                }
            }
        }

        let mut point_locs = vec![Vec::new(); PIP_GRID_DIM * PIP_GRID_DIM];
        for &mi in &point_loc_indices {
            let a = &macros[mi as usize];
            let pad_lat = 0.10;
            let pad_lon = 0.10 / a.lat.to_radians().cos().abs().max(0.2);
            let y0 = cell_coord(a.lat - pad_lat, min_lat, lat_span);
            let y1 = cell_coord(a.lat + pad_lat, min_lat, lat_span);
            let x0 = cell_coord(a.lon - pad_lon, min_lon, lon_span);
            let x1 = cell_coord(a.lon + pad_lon, min_lon, lon_span);
            for y in y0..=y1 {
                let row = y * PIP_GRID_DIM;
                for x in x0..=x1 {
                    point_locs[row + x].push(mi);
                }
            }
        }

        let mut county_to_loc = HashMap::new();
        let mut region_to_loc = HashMap::new();
        let point_loc_norms: Vec<(u32, String)> = point_loc_indices
            .iter()
            .map(|&mi| (mi, normalize_attribute(&macros[mi as usize].name)))
            .collect();
        for pe in &polys[2] {
            if pe.area < 0.50 {
                let cty = &macros[pe.macro_idx as usize];
                let cn = normalize_attribute(&cty.name);
                if let Some(&(lmi, _)) = point_loc_norms.iter().find(|&&(lmi, ref ln)| {
                    if *ln != cn {
                        return false;
                    }
                    let l = &macros[lmi as usize];
                    pe.contains(l.lat, l.lon) || pe.edge_dist_m(l.lat, l.lon) <= 500.0
                }) {
                    county_to_loc.insert(pe.macro_idx, lmi);
                }
            }
        }
        for pe in &polys[1] {
            if pe.area < 1.50 {
                let reg = &macros[pe.macro_idx as usize];
                let rn = normalize_attribute(&reg.name);
                if let Some(&(lmi, _)) = point_loc_norms.iter().find(|&&(lmi, ref ln)| {
                    if *ln != rn {
                        return false;
                    }
                    let l = &macros[lmi as usize];
                    pe.contains(l.lat, l.lon) || pe.edge_dist_m(l.lat, l.lon) <= 500.0
                }) {
                    region_to_loc.insert(pe.macro_idx, lmi);
                }
            }
        }

        Self {
            macros,
            min_lat,
            min_lon,
            lat_span,
            lon_span,
            polys,
            grid,
            macro_to_poly,
            point_locs,
            county_to_loc,
            region_to_loc,
        }
    }

    #[inline]
    fn contains_macro(&self, macro_idx: u32, lat: f64, lon: f64) -> bool {
        self.macro_to_poly
            .get(&macro_idx)
            .is_some_and(|&(lyr, pi)| self.polys[lyr][pi].contains(lat, lon))
    }

    #[inline]
    fn grid_cell_idx(&self, lat: f64, lon: f64) -> usize {
        let y = cell_coord(lat, self.min_lat, self.lat_span);
        let x = cell_coord(lon, self.min_lon, self.lon_span);
        y * PIP_GRID_DIM + x
    }

    fn pick_layer_poly(&self, layer: usize, lat: f64, lon: f64) -> u32 {
        let cell = self.grid_cell_idx(lat, lon);
        let cands = &self.grid[layer][cell];
        for &pi in cands {
            let pe = &self.polys[layer][pi as usize];
            if pe.contains(lat, lon) {
                return pe.macro_idx;
            }
        }
        if layer == 3 {
            let mut best_sliver: Option<(f64, u32)> = None;
            for &pi in cands {
                let pe = &self.polys[layer][pi as usize];
                if pe.total_verts <= 4_000
                    && lat >= pe.min_lat - 0.002
                    && lat <= pe.max_lat + 0.002
                    && lon >= pe.min_lon - 0.003
                    && lon <= pe.max_lon + 0.003
                {
                    let em = pe.edge_dist_m(lat, lon);
                    if em <= PIP_BORDER_SLIVER_M && best_sliver.is_none_or(|(pd, _)| em < pd) {
                        best_sliver = Some((em, pe.macro_idx));
                    }
                }
            }
            return best_sliver.map(|(_, idx)| idx).unwrap_or(NO_ADMIN);
        }
        NO_ADMIN
    }

    fn resolve_locality_with_parents(&self, lat: f64, lon: f64, region: u32, county: u32) -> u32 {
        let poly_loc = self.pick_layer_poly(3, lat, lon);
        if poly_loc != NO_ADMIN {
            return poly_loc;
        }
        if county != NO_ADMIN {
            if let Some(&loc) = self.county_to_loc.get(&county) {
                return loc;
            }
        }
        if region != NO_ADMIN {
            if let Some(&loc) = self.region_to_loc.get(&region) {
                return loc;
            }
        }
        let cell = self.grid_cell_idx(lat, lon);
        let mut best: Option<(f64, u32)> = None;
        for &mi in &self.point_locs[cell] {
            let a = &self.macros[mi as usize];
            let d = haversine_meters(lat, lon, a.lat, a.lon);
            if d > 10_000.0 {
                continue;
            }
            if county != NO_ADMIN
                && a.popularity() < 0.85
                && !self.contains_macro(county, a.lat, a.lon)
            {
                continue;
            }
            let metric = d / (0.6 + a.popularity());
            if best.is_none_or(|(pm, _)| metric < pm) {
                best = Some((metric, mi));
            }
        }
        best.map(|(_, mi)| mi).unwrap_or(NO_ADMIN)
    }

    fn resolve_parents(&self, lat: f64, lon: f64) -> [u32; 4] {
        if !lat.is_finite() || !lon.is_finite() {
            return [NO_ADMIN; 4];
        }
        let country = self.pick_layer_poly(0, lat, lon);
        let region = self.pick_layer_poly(1, lat, lon);
        let county = self.pick_layer_poly(2, lat, lon);
        let locality = self.resolve_locality_with_parents(lat, lon, region, county);
        [country, region, county, locality]
    }

    fn resolve_locality(&self, lat: f64, lon: f64) -> u32 {
        if !lat.is_finite() || !lon.is_finite() {
            return NO_ADMIN;
        }
        let poly_loc = self.pick_layer_poly(3, lat, lon);
        if poly_loc != NO_ADMIN {
            return poly_loc;
        }
        if !self.county_to_loc.is_empty() {
            let county = self.pick_layer_poly(2, lat, lon);
            if county != NO_ADMIN {
                if let Some(&loc) = self.county_to_loc.get(&county) {
                    return loc;
                }
            }
        }
        if !self.region_to_loc.is_empty() {
            let region = self.pick_layer_poly(1, lat, lon);
            if region != NO_ADMIN {
                if let Some(&loc) = self.region_to_loc.get(&region) {
                    return loc;
                }
            }
        }
        NO_ADMIN
    }
}

#[inline]
fn cell_coord(val: f64, min_val: f64, span: f64) -> usize {
    let f = ((val - min_val) / span * (PIP_GRID_DIM as f64)).floor() as isize;
    f.clamp(0, (PIP_GRID_DIM - 1) as isize) as usize
}

fn linestring_dist_m(lat: f64, lon: f64, ls: &LineString<f64>) -> f64 {
    if ls.0.len() < 2 {
        return ls
            .0
            .first()
            .map(|c| haversine_meters(lat, lon, c.y, c.x))
            .unwrap_or(f64::INFINITY);
    }
    let cos_lat = lat.to_radians().cos().abs().max(0.2);
    let mut best = f64::INFINITY;
    for w in ls.0.windows(2) {
        let (a, b): (Coord<f64>, Coord<f64>) = (w[0], w[1]);
        let dx = (b.x - a.x) * cos_lat;
        let dy = b.y - a.y;
        let denom = dx * dx + dy * dy;
        let t = if denom > 1e-18 {
            (((lon - a.x) * cos_lat * dx + (lat - a.y) * dy) / denom).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let d = haversine_meters(lat, lon, a.y + t * (b.y - a.y), a.x + t * (b.x - a.x));
        if d < best {
            best = d;
        }
    }
    best
}
