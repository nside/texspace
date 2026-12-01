//! Builders for immutable TXG v1 router (`router.txg`) and shard (`<shard>.txg`) archives.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use geo::Geometry;
use texspace_spatial::S2Footprint;

use crate::codec::*;
use crate::format::*;

const ROUTER_ATTR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const ROUTER_ADMIN_BLOCK_TARGET_RAW: usize = 56 * 1024;
const SHARD_ATTR_BLOCK_TARGET_RAW: usize = 48 * 1024;
const SHARD_POST_BLOCK_TARGET_PAIRS: usize = 2_400;
const SHARD_ENT_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADDR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const SHARD_ADMIN_BLOCK_TARGET_RAW: usize = 64 * 1024;
const INLINE_POSTING_MAX: usize = 24;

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

    // 3. Relocate fence offsets past HEADER + compressed Root Block (2-pass fixed point).
    let mut data_base = HEADER_SIZE as u64;
    let (root_raw_len, root_comp) = loop {
        let relocated_attr: Vec<StrFence> = attr_fences_rel
            .iter()
            .map(|f| StrFence {
                first_key: f.first_key.clone(),
                block: BlockRef {
                    offset: f.block.offset + data_base,
                    comp_len: f.block.comp_len,
                    raw_len: f.block.raw_len,
                },
            })
            .collect();
        let relocated_admin: Vec<StrFence> = admin_fences_rel
            .iter()
            .map(|f| StrFence {
                first_key: f.first_key.clone(),
                block: BlockRef {
                    offset: f.block.offset + data_base,
                    comp_len: f.block.comp_len,
                    raw_len: f.block.raw_len,
                },
            })
            .collect();
        let root = RouterRoot {
            compression,
            shards: shards.clone(),
            attr_fences: relocated_attr,
            admin_fences: relocated_admin,
        };
        let raw = root.encode(data_base);
        let comp = compress_block(&raw, compression)?;
        let new_base = HEADER_SIZE as u64 + comp.len() as u64;
        if new_base == data_base {
            break (raw.len() as u64, comp);
        }
        data_base = new_base;
    };

    let header = RouterHeader {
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

    // 9. Relocate all block offsets past HEADER + compressed Root Block (2-pass fixed point).
    let mut data_base = HEADER_SIZE as u64;
    let (root_raw_len, root_comp) = loop {
        let root = ShardRoot {
            compression,
            shard_id: shard_id.to_string(),
            min_lat,
            min_lon,
            max_lat,
            max_lon,
            macro_admin_block: BlockRef {
                offset: macro_rel.offset + data_base,
                comp_len: macro_rel.comp_len,
                raw_len: macro_rel.raw_len,
            },
            attr_fences: attr_fences_rel
                .iter()
                .map(|f| StrFence {
                    first_key: f.first_key.clone(),
                    block: BlockRef {
                        offset: f.block.offset + data_base,
                        comp_len: f.block.comp_len,
                        raw_len: f.block.raw_len,
                    },
                })
                .collect(),
            post_blocks: post_blocks_rel
                .iter()
                .map(|p| PostBlockMeta {
                    first_s2_cell: p.first_s2_cell,
                    last_s2_cell: p.last_s2_cell,
                    block: BlockRef {
                        offset: p.block.offset + data_base,
                        comp_len: p.block.comp_len,
                        raw_len: p.block.raw_len,
                    },
                })
                .collect(),
            ent_fences: ent_fences_rel
                .iter()
                .map(|f| EntFence {
                    first_hilbert_id: f.first_hilbert_id,
                    first_s2_cell: f.first_s2_cell,
                    last_s2_cell: f.last_s2_cell,
                    block: BlockRef {
                        offset: f.block.offset + data_base,
                        comp_len: f.block.comp_len,
                        raw_len: f.block.raw_len,
                    },
                })
                .collect(),
            addr_fences: addr_fences_rel
                .iter()
                .map(|f| AddrFence {
                    first_street_id: f.first_street_id,
                    first_hn_key: f.first_hn_key,
                    block: BlockRef {
                        offset: f.block.offset + data_base,
                        comp_len: f.block.comp_len,
                        raw_len: f.block.raw_len,
                    },
                })
                .collect(),
            admin_fences: admin_fences_rel
                .iter()
                .map(|f| AdminFence {
                    first_s2_cell: f.first_s2_cell,
                    last_s2_cell: f.last_s2_cell,
                    block: BlockRef {
                        offset: f.block.offset + data_base,
                        comp_len: f.block.comp_len,
                        raw_len: f.block.raw_len,
                    },
                })
                .collect(),
        };
        let raw = root.encode(data_base);
        let comp = compress_block(&raw, compression)?;
        let new_base = HEADER_SIZE as u64 + comp.len() as u64;
        if new_base == data_base {
            break (raw.len() as u64, comp);
        }
        data_base = new_base;
    };

    let header = ShardHeader {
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
