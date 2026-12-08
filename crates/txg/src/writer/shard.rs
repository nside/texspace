//! Shard archive writer (`TXGS\x04` — `<shard>.txg`).

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use geo::{BoundingRect, Geometry};
use texspace_spatial::S2Footprint;

use crate::codec::{
    BlockRef, Compression, HEADER_SIZE, NO_ADMIN, TXG_VERSION, compress_block, hn_sort_key,
    s2_cell_l30,
};
use crate::format::{
    AddrFence, AdminFence, AttrPostings, AttrRow, ENT_FLAG_HAS_ADDRS, EntFence, ShardHeader,
    ShardRoot, SpilledPostPageRef, StrFence, TxgAddr, TxgAdmin, TxgEntity, encode_admin_block,
};
use crate::v4::{
    AdminNameEntry, MacroPolyFence, PoiFence, PoiTokRow, RgeoAddr, RgeoFence, RgeoStreet, RgeoTile,
    classify_poi_categories, encode_addr_block, encode_admin_names_block, encode_attr_block,
    encode_ent_block, encode_poi_block, encode_poi_tok_block, encode_post_page, encode_rgeo_tile,
    extract_poi_index_tokens, extract_street_index_tokens,
};

use super::pip::MacroPipIndex;
use super::{append_compressed_block, now_unix, pack_chunked_blocks, write_archive_atomic};

const SHARD_ATTR_BLOCK_TARGET_RAW: usize = 48 * 1024;
const SHARD_POST_BLOCK_TARGET_PAIRS: usize = 2_400;
const SHARD_POST_PAGE_TARGET_RAW: usize = 20 * 1024;
const SHARD_ENT_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADDR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADMIN_BLOCK_TARGET_RAW: usize = 64 * 1024;
const SHARD_MACRO_POLY_BLOCK_TARGET_RAW: usize = 24 * 1024;
const SHARD_RGEO_TILE_TARGET_RAW: usize = 16 * 1024;
const SHARD_POI_BLOCK_TARGET_RAW: usize = 24 * 1024;
const SHARD_TOK_BLOCK_TARGET_RAW: usize = 16 * 1024;
const INLINE_POSTING_MAX: usize = 64;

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
    pub is_range_anchor: bool,
    pub apn: String,
    /// Optional upper house number for multi-number cadastral parcel ranges (`0` = single number).
    pub to_hn: u32,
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
    pub macro_poly_blocks: usize,
    pub macro_admin_comp_bytes: u32,
}

struct HilbertEntities {
    entities: Vec<ShardInputEntity>,
    orig_to_hilbert: HashMap<i64, u32>,
    cells: Vec<u64>,
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
}

fn sort_entities_hilbert(mut entities: Vec<ShardInputEntity>) -> HilbertEntities {
    let mut order: Vec<(u64, u8, i64, usize)> = entities
        .iter()
        .enumerate()
        .map(|(idx, e)| (s2_cell_l30(e.lat, e.lon), e.layer, e.orig_entity_id, idx))
        .collect();
    order.sort_unstable();

    let mut sorted = Vec::with_capacity(entities.len());
    let mut orig_to_hilbert = HashMap::with_capacity(entities.len());
    let mut cells = Vec::with_capacity(entities.len());
    let mut slots: Vec<Option<ShardInputEntity>> = entities.drain(..).map(Some).collect();
    for (new_hid, (cell, _, orig_id, old_idx)) in order.into_iter().enumerate() {
        let e = slots[old_idx].take().unwrap();
        orig_to_hilbert.insert(orig_id, new_hid as u32);
        cells.push(cell);
        sorted.push(e);
    }

    let (mut min_lat, mut max_lat) = (90.0_f64, -90.0_f64);
    let (mut min_lon, mut max_lon) = (180.0_f64, -180.0_f64);
    for e in &sorted {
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

    HilbertEntities {
        entities: sorted,
        orig_to_hilbert,
        cells,
        min_lat,
        max_lat,
        min_lon,
        max_lon,
    }
}

fn remap_addresses(
    addrs: Vec<ShardInputAddr>,
    orig_to_hilbert: &HashMap<i64, u32>,
    entity_count: usize,
) -> (Vec<bool>, Vec<TxgAddr>, Vec<ShardInputAddr>) {
    let mut has_addr = vec![false; entity_count];
    let mut mapped_addrs = Vec::with_capacity(addrs.len());
    let mut rgeo_only_parcels = Vec::new();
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
                is_range_anchor: a.is_range_anchor,
                apn: a.apn,
                locality_override: NO_ADMIN,
                to_hn: a.to_hn,
            });
        } else if a.orig_street_id == 0 && a.is_parcel && !a.apn.is_empty() {
            rgeo_only_parcels.push(a);
        }
    }
    mapped_addrs.sort_by(|a, b| {
        a.street_hilbert_id
            .cmp(&b.street_hilbert_id)
            .then_with(|| a.hn_key.cmp(&b.hn_key))
            .then_with(|| a.housenumber.cmp(&b.housenumber))
            .then_with(|| a.is_range_anchor.cmp(&b.is_range_anchor))
            .then_with(|| b.is_parcel.cmp(&a.is_parcel))
            .then_with(|| a.to_hn.cmp(&b.to_hn))
    });
    mapped_addrs.dedup_by(|a, b| {
        a.street_hilbert_id == b.street_hilbert_id
            && a.housenumber.eq_ignore_ascii_case(&b.housenumber)
    });
    (has_addr, mapped_addrs, rgeo_only_parcels)
}

fn collect_admins(
    sorted_entities: &[ShardInputEntity],
    ordered_cells: &[u64],
) -> (Vec<TxgAdmin>, Vec<TxgAdmin>) {
    let mut macro_admins = Vec::new();
    let mut local_admins = Vec::new();
    for (hid, e) in sorted_entities.iter().enumerate() {
        let admin = || TxgAdmin {
            s2_cell: ordered_cells[hid],
            layer: e.layer,
            pop_q8: (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
            lat: e.lat,
            lon: e.lon,
            name: e.name.clone(),
            geometry: e.geometry.clone(),
        };
        match e.layer {
            0..=3 => macro_admins.push(admin()),
            4 | 5 | 7 => local_admins.push(admin()),
            _ => {}
        }
    }
    (macro_admins, local_admins)
}

/// Write bucketed `POST` pages (zero `POST_dir` in `ShardRoot`) & build `AttrRow`s.
fn pack_postings_and_attrs(
    mut attrs: Vec<ShardInputAttr>,
    orig_to_hilbert: &HashMap<i64, u32>,
    compression: Compression,
    data_buf: &mut Vec<u8>,
) -> Result<(Vec<AttrRow>, usize)> {
    attrs.sort_by(|a, b| a.norm.cmp(&b.norm));
    let mut attr_rows = Vec::with_capacity(attrs.len());
    let mut pending_lists: Vec<Vec<(u64, u32)>> = Vec::new();
    let mut pending_refs: Vec<(usize, usize)> = Vec::new();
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
        let raw = encode_post_page(lists);
        let bref = append_compressed_block(data_buf, &raw, compression)?;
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

    for a in attrs {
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

        if pairs.len() <= INLINE_POSTING_MAX {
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
        let chunks: Vec<Vec<(u64, u32)>> = pairs
            .chunks(SHARD_POST_BLOCK_TARGET_PAIRS)
            .map(|c| c.to_vec())
            .collect();
        let page_refs = chunks
            .iter()
            .map(|chunk| SpilledPostPageRef {
                first_s2_cell: chunk[0].0,
                last_s2_cell: chunk[chunk.len() - 1].0,
                page: BlockRef::default(),
                sub_idx: 0,
            })
            .collect();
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
                let raw = encode_post_page(std::slice::from_ref(&chunk));
                let bref = append_compressed_block(data_buf, &raw, compression)?;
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
                        data_buf,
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
                        data_buf,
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
        data_buf,
        &mut post_pages_written,
    )?;
    Ok((attr_rows, post_pages_written))
}

fn pack_rgeo_tiles(
    sorted_entities: &[ShardInputEntity],
    ent_parents: &[[u32; 5]],
    mapped_addrs: &[TxgAddr],
    rgeo_only_parcels: &[ShardInputAddr],
    pip_index: &MacroPipIndex<'_>,
    compression: Compression,
    data_buf: &mut Vec<u8>,
) -> Result<Vec<RgeoFence>> {
    if mapped_addrs.is_empty() && rgeo_only_parcels.is_empty() {
        return Ok(Vec::new());
    }
    let mut addr_cells: Vec<(u64, bool, usize)> =
        Vec::with_capacity(mapped_addrs.len() + rgeo_only_parcels.len());
    for (idx, a) in mapped_addrs.iter().enumerate() {
        if !a.is_range_anchor {
            addr_cells.push((s2_cell_l30(a.lat, a.lon), false, idx));
        }
    }
    for (idx, p) in rgeo_only_parcels.iter().enumerate() {
        addr_cells.push((s2_cell_l30(p.lat, p.lon), true, idx));
    }
    addr_cells.sort_unstable();

    pack_chunked_blocks(
        &addr_cells,
        SHARD_RGEO_TILE_TARGET_RAW,
        compression,
        data_buf,
        |&(_, is_unatt, idx)| {
            if is_unatt {
                let p = &rgeo_only_parcels[idx];
                p.housenumber.len() + p.apn.len() + 26
            } else {
                let a = &mapped_addrs[idx];
                a.housenumber.len() + if a.is_parcel { a.apn.len() + 2 } else { 0 } + 24
            }
        },
        |slice, _, _| {
            let mut street_map: HashMap<u32, u16> = HashMap::new();
            let mut unatt_parent_map: HashMap<[u32; 5], u16> = HashMap::new();
            let mut streets: Vec<RgeoStreet> = Vec::new();
            let mut tile_addrs: Vec<RgeoAddr> = Vec::with_capacity(slice.len());
            for &(cell, is_unatt, idx) in slice {
                if is_unatt {
                    let p = &rgeo_only_parcels[idx];
                    let parents = pip_index.resolve_parents(p.lat, p.lon);
                    let sidx = *unatt_parent_map.entry(parents).or_insert_with(|| {
                        let id = streets.len() as u16;
                        streets.push(RgeoStreet {
                            hilbert_id: u32::MAX,
                            pop_q8: 0,
                            name: String::new(),
                            parent_admins: parents,
                        });
                        id
                    });
                    tile_addrs.push(RgeoAddr {
                        s2_cell: cell,
                        street_idx: sidx,
                        lat: p.lat,
                        lon: p.lon,
                        housenumber: p.housenumber.clone(),
                        postcode: p.postcode.clone(),
                        is_parcel: true,
                        apn: p.apn.clone(),
                        locality_override: NO_ADMIN,
                    });
                } else {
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
            }
            encode_rgeo_tile(&RgeoTile {
                streets,
                addrs: tile_addrs,
            })
        },
        |slice, _, _, block| RgeoFence {
            first_s2_cell: slice[0].0,
            last_s2_cell: slice[slice.len() - 1].0,
            block,
        },
    )
}

/// Unified inverted token index writer for Section 8 (`POI_TOK`) and Section 9 (`ST_TOK`).
fn pack_token_inverted_index(
    sorted_entities: &[ShardInputEntity],
    indices: &[usize],
    max_postings: usize,
    extract_tokens: impl Fn(&str) -> Vec<String>,
    compression: Compression,
    data_buf: &mut Vec<u8>,
) -> Result<Vec<StrFence>> {
    if indices.is_empty() {
        return Ok(Vec::new());
    }
    let mut tok_map: HashMap<String, Vec<u32>> = HashMap::new();
    for &i in indices {
        let hid = i as u32;
        for tok in extract_tokens(&sorted_entities[i].name) {
            let list = tok_map.entry(tok).or_default();
            if list.len() <= max_postings && list.last().copied() != Some(hid) {
                list.push(hid);
            }
        }
    }
    let mut tok_rows: Vec<PoiTokRow> = tok_map
        .into_iter()
        .filter(|(_, hids)| !hids.is_empty() && hids.len() <= max_postings)
        .map(|(token, hids)| PoiTokRow { token, hids })
        .collect();
    tok_rows.sort_by(|a, b| a.token.cmp(&b.token));

    pack_chunked_blocks(
        &tok_rows,
        SHARD_TOK_BLOCK_TARGET_RAW,
        compression,
        data_buf,
        |r| r.token.len() + r.hids.len() * 3 + 8,
        |sl, _, _| encode_poi_tok_block(sl),
        |sl, _, _, block| StrFence {
            first_key: sl[0].token.clone(),
            block,
        },
    )
}

fn pack_macro_poly_blocks(
    macro_admins: &[TxgAdmin],
    fallback_bbox: [f64; 4],
    compression: Compression,
    data_buf: &mut Vec<u8>,
) -> Result<(Vec<MacroPolyFence>, u32)> {
    let [min_lat, max_lat, min_lon, max_lon] = fallback_bbox;
    let fences = pack_chunked_blocks(
        macro_admins,
        SHARD_MACRO_POLY_BLOCK_TARGET_RAW,
        compression,
        data_buf,
        |a| a.name.len() + if a.geometry.is_some() { 260 } else { 0 } + 24,
        |sl, _, _| encode_admin_block(sl, 4, 48),
        |sl, start, end, block| {
            let (mut b_min_lat, mut b_max_lat) = (90.0_f64, -90.0_f64);
            let (mut b_min_lon, mut b_max_lon) = (180.0_f64, -180.0_f64);
            for a in sl {
                if a.lat.is_finite() && a.lon.is_finite() {
                    b_min_lat = b_min_lat.min(a.lat);
                    b_max_lat = b_max_lat.max(a.lat);
                    b_min_lon = b_min_lon.min(a.lon);
                    b_max_lon = b_max_lon.max(a.lon);
                }
                if let Some(ref g) = a.geometry {
                    if let Some(r) = g.bounding_rect() {
                        if r.min().y.is_finite()
                            && r.max().y.is_finite()
                            && r.min().x.is_finite()
                            && r.max().x.is_finite()
                        {
                            b_min_lat = b_min_lat.min(r.min().y);
                            b_max_lat = b_max_lat.max(r.max().y);
                            b_min_lon = b_min_lon.min(r.min().x);
                            b_max_lon = b_max_lon.max(r.max().x);
                        }
                    }
                }
            }
            if b_min_lat > b_max_lat {
                b_min_lat = min_lat;
                b_max_lat = max_lat;
                b_min_lon = min_lon;
                b_max_lon = max_lon;
            }
            MacroPolyFence {
                first_admin_idx: start as u32,
                last_admin_idx: (end - 1) as u32,
                min_lat: b_min_lat,
                min_lon: b_min_lon,
                max_lat: b_max_lat,
                max_lon: b_max_lon,
                block,
            }
        },
    )?;
    let total_comp = fences
        .iter()
        .map(|f| f.block.comp_len)
        .fold(0u32, u32::saturating_add);
    Ok((fences, total_comp))
}

/// Write a pure TXG v4 shard (`TXGS\x04`) with:
/// - **Contiguous `ADMIN_NAMES`** immediately after `ShardRoot` (loaded in 1-RTT `0..shard_root_end` probe)
/// - **Partitioned 24 KiB `MACRO_POLY` blocks** (indexed by both `admin_idx` range AND union bbox)
/// - **5-slot pack-time admin hierarchy** (`[country, region, county, locality, sublocality]`) with
///   LGA/metro promotion (`London`, `Tokyo`, `Brisbane`, etc.)
/// - **Bucketed 20 KiB `POST` pages** (`INLINE_POSTING_MAX = 64`, zero `POST_dir` in `ShardRoot`)
/// - **SoA columnar `ENTS` (multi-segment polylines) & `ADDR` (ranged cadastral parcels `to_hn`)**
/// - **Hilbert `RGEO` spatial reverse tiles** (1-RTT rooftop/street reverse geocoding)
/// - **Category-tagged Hilbert `POIS` blocks** (`category_bits: u16` for high-precision nearby search)
pub fn write_shard_txg(
    out_path: &Path,
    shard_id: &str,
    entities: Vec<ShardInputEntity>,
    attrs: Vec<ShardInputAttr>,
    addrs: Vec<ShardInputAddr>,
    compression: Compression,
) -> Result<ShardWriteStats> {
    // 1. Assign dense Hilbert IDs ordered by `(s2_cell_l30, layer, orig_entity_id)`.
    let HilbertEntities {
        entities: sorted_entities,
        orig_to_hilbert,
        cells: ordered_cells,
        min_lat,
        max_lat,
        min_lon,
        max_lon,
    } = sort_entities_hilbert(entities);

    // 2. Remap addresses & retain unattached cadastral parcels for RGEO tiles.
    let (has_addr, mut mapped_addrs, rgeo_only_parcels) =
        remap_addresses(addrs, &orig_to_hilbert, sorted_entities.len());

    // 3. Collect admins & precompute 5-slot full-resolution PIP parent indices + rooftop overrides.
    let (macro_admins, local_admins) = collect_admins(&sorted_entities, &ordered_cells);
    let pip_index = MacroPipIndex::build(&macro_admins, min_lat, max_lat, min_lon, max_lon);
    let ent_parents: Vec<[u32; 5]> = sorted_entities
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

    // 4. Write TXS4 `ADMIN_NAMES` FIRST at offset 0 of `data_buf` (contiguous after `ShardRoot`).
    let admin_names_entries: Vec<AdminNameEntry> = macro_admins
        .iter()
        .map(|a| AdminNameEntry {
            layer: a.layer,
            pop_q8: a.pop_q8,
            name: a.name.clone(),
        })
        .collect();
    let admin_names_raw = encode_admin_names_block(&admin_names_entries);
    let admin_names_rel = append_compressed_block(&mut data_buf, &admin_names_raw, compression)?;

    // 5-6. Write bucketed `POST` pages & Section 1 (`ATTR` v4 leaf blocks).
    let (attr_rows, post_pages_written) =
        pack_postings_and_attrs(attrs, &orig_to_hilbert, compression, &mut data_buf)?;
    let attr_fences_rel = pack_chunked_blocks(
        &attr_rows,
        SHARD_ATTR_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |r| {
            let p_est = match &r.postings {
                AttrPostings::Inline(v) => v.len() * 8,
                AttrPostings::SpilledPages(p) => p.len() * 24,
            };
            r.norm.len().min(14) + r.footprint.cells().len() * 6 + p_est + 12
        },
        |sl, _, _| encode_attr_block(sl, 0),
        |sl, _, _, block| StrFence {
            first_key: sl[0].norm.clone(),
            block,
        },
    )?;

    // 7. Write Section 3 (SoA Columnar `ENTS` v4 Hilbert blocks with 5-slot parents).
    let ent_fences_rel = pack_chunked_blocks(
        &sorted_entities,
        SHARD_ENT_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |e| {
            let line_est = match e.geometry {
                Some(Geometry::LineString(_) | Geometry::MultiLineString(_)) => 80,
                _ => 0,
            };
            e.name.len() + line_est + 22
        },
        |sl, start, _| {
            let block_ents: Vec<TxgEntity> = sl
                .iter()
                .enumerate()
                .map(|(off, e)| {
                    let i = start + off;
                    TxgEntity {
                        hilbert_id: i as u32,
                        s2_cell: ordered_cells[i],
                        layer: e.layer,
                        source: e.source,
                        pop_q8: (e.popularity.clamp(0.0, 1.0) * 255.0).round() as u8,
                        flags: if has_addr[i] { ENT_FLAG_HAS_ADDRS } else { 0 },
                        lat: e.lat,
                        lon: e.lon,
                        name: e.name.clone(),
                        polyline: Vec::new(),
                        polyline_breaks: Vec::new(),
                        parent_admins: ent_parents[i],
                        category_bits: 0,
                    }
                })
                .collect();
            let raw_geoms: Vec<Option<&Geometry<f64>>> =
                sl.iter().map(|e| e.geometry.as_ref()).collect();
            encode_ent_block(&block_ents, &raw_geoms)
        },
        |_, start, end, block| EntFence {
            first_hilbert_id: start as u32,
            first_s2_cell: ordered_cells[start],
            last_s2_cell: ordered_cells[end - 1],
            block,
        },
    )?;

    // 8. Write Section 4 (SoA Columnar `ADDR` v4 blocks with optional parcel ranges `to_hn`).
    let addr_fences_rel = pack_chunked_blocks(
        &mapped_addrs,
        SHARD_ADDR_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |a| a.housenumber.len() + if a.is_parcel { a.apn.len() + 2 } else { 0 } + 10,
        |sl, _, _| encode_addr_block(sl),
        |sl, _, _, block| AddrFence {
            first_street_id: sl[0].street_hilbert_id,
            first_hn_key: sl[0].hn_key,
            block,
        },
    )?;

    // 9. Write Section 6 (`RGEO`), Section 7 (`POIS`), Section 8 (`POI_TOK`), Section 9 (`ST_TOK`).
    let rgeo_fences_rel = pack_rgeo_tiles(
        &sorted_entities,
        &ent_parents,
        &mapped_addrs,
        &rgeo_only_parcels,
        &pip_index,
        compression,
        &mut data_buf,
    )?;
    let poi_indices: Vec<usize> = sorted_entities
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e.layer, 8 | 10 | 11).then_some(i))
        .collect();
    let poi_fences_rel = pack_chunked_blocks(
        &poi_indices,
        SHARD_POI_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |&idx| sorted_entities[idx].name.len() + 24,
        |sl, _, _| {
            let block_pois: Vec<TxgEntity> = sl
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
                        category_bits: classify_poi_categories(e.layer, &e.name),
                    }
                })
                .collect();
            encode_poi_block(&block_pois)
        },
        |sl, _, _, block| PoiFence {
            first_s2_cell: ordered_cells[sl[0]],
            last_s2_cell: ordered_cells[sl[sl.len() - 1]],
            block,
        },
    )?;
    let poi_tok_fences_rel = pack_token_inverted_index(
        &sorted_entities,
        &poi_indices,
        4_000,
        extract_poi_index_tokens,
        compression,
        &mut data_buf,
    )?;
    let street_indices: Vec<usize> = sorted_entities
        .iter()
        .enumerate()
        .filter_map(|(i, e)| (e.layer == 9).then_some(i))
        .collect();
    let st_tok_fences_rel = pack_token_inverted_index(
        &sorted_entities,
        &street_indices,
        8_000,
        extract_street_index_tokens,
        compression,
        &mut data_buf,
    )?;

    // 10. Write Section 5 (Partitioned 24 KiB `MACRO_POLY` blocks + `ADMIN` Local blocks).
    let (macro_poly_fences_rel, total_macro_comp_bytes) = pack_macro_poly_blocks(
        &macro_admins,
        [min_lat, max_lat, min_lon, max_lon],
        compression,
        &mut data_buf,
    )?;
    let admin_fences_rel = pack_chunked_blocks(
        &local_admins,
        SHARD_ADMIN_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |a| a.name.len() + if a.geometry.is_some() { 180 } else { 0 } + 20,
        |sl, _, _| encode_admin_block(sl, 4, 64),
        |sl, _, _, block| AdminFence {
            first_s2_cell: sl[0].s2_cell,
            last_s2_cell: sl[sl.len() - 1].s2_cell,
            block,
        },
    )?;

    // 11. Encode TXS4 ShardRoot & write atomically.
    let attr_blocks = attr_fences_rel.len();
    let ent_blocks = ent_fences_rel.len();
    let addr_blocks = addr_fences_rel.len();
    let admin_blocks = admin_fences_rel.len();
    let macro_poly_blocks = macro_poly_fences_rel.len();

    let root = ShardRoot {
        version: TXG_VERSION,
        compression,
        shard_id: shard_id.to_string(),
        min_lat,
        min_lon,
        max_lat,
        max_lon,
        admin_names_block: admin_names_rel,
        macro_poly_fences: macro_poly_fences_rel,
        attr_fences: attr_fences_rel,
        ent_fences: ent_fences_rel,
        addr_fences: addr_fences_rel,
        admin_fences: admin_fences_rel,
        rgeo_fences: rgeo_fences_rel,
        poi_fences: poi_fences_rel,
        poi_tok_fences: poi_tok_fences_rel,
        st_tok_fences: st_tok_fences_rel,
    };
    let root_raw = root.encode(0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = ShardHeader {
        version: TXG_VERSION,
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
    write_archive_atomic(out_path, &header.to_bytes(), &root_comp, &data_buf)?;

    Ok(ShardWriteStats {
        shard_id: shard_id.to_string(),
        file_bytes: HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        root_end_offset: (HEADER_SIZE + root_comp.len() + admin_names_rel.comp_len as usize) as u32,
        entity_count: sorted_entities.len() as u32,
        address_count: mapped_addrs.len() as u64,
        attr_count: attr_rows.len() as u64,
        attr_blocks,
        post_blocks: post_pages_written,
        ent_blocks,
        addr_blocks,
        admin_blocks,
        macro_poly_blocks,
        macro_admin_comp_bytes: total_macro_comp_bytes,
    })
}
