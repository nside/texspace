//! Structured records, roots, fences, and headers for TXG v4 archives (`TXGR\x04` & `TXGS\x04`).

use anyhow::{Result, bail};
use geo::Geometry;
use serde::{Deserialize, Serialize};
use texspace_spatial::S2Footprint;

use crate::codec::*;
use crate::v4::{MacroPolyFence, PoiFence, RgeoFence, ShardSet};

// ---------------------------------------------------------------------------
// 64-byte Archive Headers (Pure TXG v4 — zero legacy v2/v3 baggage)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RouterHeader {
    pub version: u8,
    pub compression: Compression,
    pub flags: u8,
    pub shard_count: u16,
    pub root_offset: u64,
    pub root_comp_len: u64,
    pub root_raw_len: u64,
    pub total_attrs: u64,
    pub total_admins: u64,
    pub created_unix: u64,
}

impl RouterHeader {
    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..8].copy_from_slice(&MAGIC_ROUTER);
        buf[8] = self.compression as u8;
        buf[9] = self.flags;
        buf[10..12].copy_from_slice(&self.shard_count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.root_offset.to_le_bytes());
        buf[24..32].copy_from_slice(&self.root_comp_len.to_le_bytes());
        buf[32..40].copy_from_slice(&self.root_raw_len.to_le_bytes());
        buf[40..48].copy_from_slice(&self.total_attrs.to_le_bytes());
        buf[48..56].copy_from_slice(&self.total_admins.to_le_bytes());
        buf[56..64].copy_from_slice(&self.created_unix.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self> {
        if buf.len() < HEADER_SIZE {
            bail!("TXGR header truncated ({} < {HEADER_SIZE} bytes)", buf.len());
        }
        if buf[0..8] != MAGIC_ROUTER {
            bail!("invalid TXGR magic header (expected TXG v4 `TXGR\\x04`; repack older shards with `texspace pack-txg`)");
        }
        Ok(Self {
            version: TXG_VERSION,
            compression: Compression::from_u8(buf[8])?,
            flags: buf[9],
            shard_count: u16::from_le_bytes([buf[10], buf[11]]),
            root_offset: u64::from_le_bytes(buf[16..24].try_into()?),
            root_comp_len: u64::from_le_bytes(buf[24..32].try_into()?),
            root_raw_len: u64::from_le_bytes(buf[32..40].try_into()?),
            total_attrs: u64::from_le_bytes(buf[40..48].try_into()?),
            total_admins: u64::from_le_bytes(buf[48..56].try_into()?),
            created_unix: u64::from_le_bytes(buf[56..64].try_into()?),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ShardHeader {
    pub version: u8,
    pub compression: Compression,
    pub flags: u8,
    pub entity_count: u32,
    pub root_offset: u64,
    pub root_comp_len: u64,
    pub root_raw_len: u64,
    pub address_count: u64,
    pub attr_count: u64,
    pub created_unix: u64,
}

impl ShardHeader {
    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..8].copy_from_slice(&MAGIC_SHARD);
        buf[8] = self.compression as u8;
        buf[9] = self.flags;
        buf[12..16].copy_from_slice(&self.entity_count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.root_offset.to_le_bytes());
        buf[24..32].copy_from_slice(&self.root_comp_len.to_le_bytes());
        buf[32..40].copy_from_slice(&self.root_raw_len.to_le_bytes());
        buf[40..48].copy_from_slice(&self.address_count.to_le_bytes());
        buf[48..56].copy_from_slice(&self.attr_count.to_le_bytes());
        buf[56..64].copy_from_slice(&self.created_unix.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self> {
        if buf.len() < HEADER_SIZE {
            bail!("TXGS header truncated ({} < {HEADER_SIZE} bytes)", buf.len());
        }
        if buf[0..8] != MAGIC_SHARD {
            bail!("invalid TXGS magic header (expected TXG v4 `TXGS\\x04`; repack older shards with `texspace pack-txg`)");
        }
        Ok(Self {
            version: TXG_VERSION,
            compression: Compression::from_u8(buf[8])?,
            flags: buf[9],
            entity_count: u32::from_le_bytes(buf[12..16].try_into()?),
            root_offset: u64::from_le_bytes(buf[16..24].try_into()?),
            root_comp_len: u64::from_le_bytes(buf[24..32].try_into()?),
            root_raw_len: u64::from_le_bytes(buf[32..40].try_into()?),
            address_count: u64::from_le_bytes(buf[40..48].try_into()?),
            attr_count: u64::from_le_bytes(buf[48..56].try_into()?),
            created_unix: u64::from_le_bytes(buf[56..64].try_into()?),
        })
    }
}

// ---------------------------------------------------------------------------
// Router Root & Leaf Row Types (TXR4)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShardCatalogEntry {
    pub shard_id: String,
    pub rel_path: String,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    pub entity_count: u32,
    pub address_count: u64,
    /// Exact byte count `HEADER_SIZE + root_comp_len + admin_names_comp_len` (1-RTT boot probe).
    pub shard_root_end: u32,
}

#[derive(Clone, Debug)]
pub struct StrFence {
    pub first_key: String,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub struct RouterRoot {
    pub version: u8,
    pub compression: Compression,
    pub shards: Vec<ShardCatalogEntry>,
    pub attr_fences: Vec<StrFence>,
    pub admin_fences: Vec<StrFence>,
    /// Popularity-tiered global places (~200k-300k prominent cities/airports/landmarks) for
    /// 1-RTT unfocused 4/6/8-char autocomplete without alphabetical starvation!
    pub hot_place_fences: Vec<StrFence>,
    /// Lazy global 3-char trigram index over prominent places (0 bytes on normal queries;
    /// 1-RTT recovery for char-0/1 city/landmark typos like `"Kondon"`, `"Parys"`, `"Tokio"`).
    pub trigram_fences: Vec<StrFence>,
    /// Boot-resident 3-char unambiguous postal prefix table (0 extra RTTs).
    pub postal_prefixes: Vec<(String, Vec<u16>)>,
    /// Boot-resident top global countries/regions/cities sorted by `name_norm` (0 extra RTTs).
    pub top_admins: Vec<RouterAdminRow>,
}

impl RouterRoot {
    pub fn encode(&self, data_base_offset: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(65_536);
        write_uvarint(&mut out, self.shards.len() as u64);
        for s in &self.shards {
            write_str(&mut out, &s.shard_id);
            write_str(&mut out, &s.rel_path);
            out.extend_from_slice(&deg_to_e7(s.min_lat).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(s.min_lon).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(s.max_lat).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(s.max_lon).to_le_bytes());
            write_uvarint(&mut out, s.entity_count as u64);
            write_uvarint(&mut out, s.address_count);
            write_uvarint(&mut out, s.shard_root_end as u64);
        }
        encode_str_fences(&mut out, &self.attr_fences, data_base_offset);
        encode_str_fences(&mut out, &self.admin_fences, data_base_offset);
        encode_str_fences(&mut out, &self.hot_place_fences, data_base_offset);
        encode_str_fences(&mut out, &self.trigram_fences, data_base_offset);

        write_uvarint(&mut out, self.postal_prefixes.len() as u64);
        let mut prev = "";
        for (pref, sids) in &self.postal_prefixes {
            write_front_coded(&mut out, prev, pref);
            write_uvarint(&mut out, sids.len() as u64);
            for &sid in sids {
                out.extend_from_slice(&sid.to_le_bytes());
            }
            prev = pref;
        }
        let ta_raw = crate::v4::encode_router_admin_block(&self.top_admins);
        write_uvarint(&mut out, ta_raw.len() as u64);
        out.extend_from_slice(&ta_raw);
        out
    }

    pub fn decode(raw: &[u8], compression: Compression, data_base_offset: u64) -> Result<Self> {
        let mut r = BinReader::new(raw);
        let n_shards = r.read_uvarint()? as usize;
        let mut shards = Vec::with_capacity(n_shards);
        for _ in 0..n_shards {
            let shard_id = r.read_str()?;
            let rel_path = r.read_str()?;
            let min_lat = e7_to_deg(r.read_i32()?);
            let min_lon = e7_to_deg(r.read_i32()?);
            let max_lat = e7_to_deg(r.read_i32()?);
            let max_lon = e7_to_deg(r.read_i32()?);
            let entity_count = r.read_uvarint()? as u32;
            let address_count = r.read_uvarint()?;
            let shard_root_end = r.read_uvarint()? as u32;
            shards.push(ShardCatalogEntry {
                shard_id,
                rel_path,
                min_lat,
                min_lon,
                max_lat,
                max_lon,
                entity_count,
                address_count,
                shard_root_end,
            });
        }
        let attr_fences = decode_str_fences(&mut r, data_base_offset)?;
        let admin_fences = decode_str_fences(&mut r, data_base_offset)?;
        let hot_place_fences = decode_str_fences(&mut r, data_base_offset)?;
        let trigram_fences = decode_str_fences(&mut r, data_base_offset)?;

        let np = r.read_uvarint()? as usize;
        let mut postal_prefixes = Vec::with_capacity(np);
        let mut prev = String::new();
        for _ in 0..np {
            let p = r.read_front_coded(&prev)?;
            let ns = r.read_uvarint()? as usize;
            let mut sids = Vec::with_capacity(ns);
            for _ in 0..ns {
                sids.push(r.read_u16()?);
            }
            prev = p.clone();
            postal_prefixes.push((p, sids));
        }
        let ta_len = r.read_uvarint()? as usize;
        let ta_bytes = r.read_exact(ta_len)?;
        let top_admins = crate::v4::decode_router_admin_block(ta_bytes)?;

        Ok(Self {
            version: TXG_VERSION,
            compression,
            shards,
            attr_fences,
            admin_fences,
            hot_place_fences,
            trigram_fences,
            postal_prefixes,
            top_admins,
        })
    }

    pub fn find_boot_admins(&self, key: &str) -> &[RouterAdminRow] {
        if self.top_admins.is_empty() {
            return &[];
        }
        let start = self.top_admins.partition_point(|r| r.name_norm.as_str() < key);
        let mut end = start;
        while end < self.top_admins.len() && self.top_admins[end].name_norm == key {
            end += 1;
        }
        &self.top_admins[start..end]
    }

    pub fn find_postal_prefix(&self, prefix: &str) -> Option<&[u16]> {
        self.postal_prefixes
            .binary_search_by(|(p, _)| p.as_str().cmp(prefix))
            .ok()
            .map(|idx| self.postal_prefixes[idx].1.as_slice())
    }

    pub fn find_attr_block(&self, key: &str) -> Option<&StrFence> {
        find_str_fence(&self.attr_fences, key)
    }

    pub fn find_admin_prefix_blocks(&self, prefix: &str, max_blocks: usize) -> Vec<&StrFence> {
        find_str_prefix_fences(&self.admin_fences, prefix, max_blocks)
    }

    pub fn find_hot_place_prefix_blocks(&self, prefix: &str, max_blocks: usize) -> Vec<&StrFence> {
        find_str_prefix_fences(&self.hot_place_fences, prefix, max_blocks)
    }

    pub fn find_trigram_block(&self, trigram: &str) -> Option<&StrFence> {
        find_str_fence(&self.trigram_fences, trigram)
    }
}

pub fn find_str_fence<'a>(fences: &'a [StrFence], key: &str) -> Option<&'a StrFence> {
    if fences.is_empty() {
        return None;
    }
    let idx = fences.partition_point(|f| f.first_key.as_str() <= key);
    if idx == 0 {
        None
    } else {
        Some(&fences[idx - 1])
    }
}

pub fn find_str_prefix_fences<'a>(
    fences: &'a [StrFence],
    prefix: &str,
    max_blocks: usize,
) -> Vec<&'a StrFence> {
    if fences.is_empty() || prefix.is_empty() {
        return Vec::new();
    }
    let start = fences
        .partition_point(|f| f.first_key.as_str() <= prefix)
        .saturating_sub(1);
    let mut out = Vec::new();
    for f in &fences[start..] {
        if out.len() >= max_blocks {
            break;
        }
        if !out.is_empty() && !f.first_key.starts_with(prefix) && f.first_key.as_str() > prefix {
            break;
        }
        out.push(f);
    }
    out
}

fn encode_str_fences(out: &mut Vec<u8>, fences: &[StrFence], base: u64) {
    write_uvarint(out, fences.len() as u64);
    let mut prev_key = "";
    let mut cursor = base;
    for f in fences {
        write_front_coded(out, prev_key, &f.first_key);
        write_svarint(out, f.block.offset as i64 - cursor as i64);
        write_uvarint(out, f.block.comp_len as u64);
        write_uvarint(out, f.block.raw_len as u64);
        cursor = f.block.offset + f.block.comp_len as u64;
        prev_key = &f.first_key;
    }
}

fn decode_str_fences(r: &mut BinReader<'_>, base: u64) -> Result<Vec<StrFence>> {
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev_key = String::new();
    let mut cursor = base as i64;
    for _ in 0..n {
        let key = r.read_front_coded(&prev_key)?;
        let off = (cursor + r.read_svarint()?) as u64;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        cursor = off as i64 + comp_len as i64;
        prev_key = key.clone();
        out.push(StrFence {
            first_key: key,
            block: BlockRef {
                offset: off,
                comp_len,
                raw_len,
            },
        });
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct AttrShardRow {
    pub attr_norm: String,
    pub shard_mask: u128,
    pub shard_set: ShardSet,
    pub top_shards: Vec<(u16, u8)>,
}

#[derive(Clone, Debug)]
pub struct RouterAdminRow {
    pub name_norm: String,
    pub display_name: String,
    pub layer: u8,
    pub pop_q8: u8,
    pub shard_idx: u16,
    pub lat: f64,
    pub lon: f64,
}

// ---------------------------------------------------------------------------
// Shard Root & Fences (TXS4 — zero monolithic MACRO_ADMIN, zero POST_dir)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct EntFence {
    pub first_hilbert_id: u32,
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub block: BlockRef,
}

#[derive(Clone, Copy, Debug)]
pub struct AddrFence {
    pub first_street_id: u32,
    pub first_hn_key: u64,
    pub block: BlockRef,
}

#[derive(Clone, Copy, Debug)]
pub struct AdminFence {
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub block: BlockRef,
}

#[derive(Clone, Debug)]
pub struct ShardRoot {
    pub version: u8,
    pub compression: Compression,
    pub shard_id: String,
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    /// Contiguous `ADMIN_NAMES` block immediately after `ShardRoot` (loaded in 1-RTT boot probe).
    pub admin_names_block: BlockRef,
    /// Partitioned ~24 KiB `MACRO_POLY` blocks (replaces monolithic `macro_admin_block`!).
    pub macro_poly_fences: Vec<MacroPolyFence>,
    pub attr_fences: Vec<StrFence>,
    pub ent_fences: Vec<EntFence>,
    pub addr_fences: Vec<AddrFence>,
    pub admin_fences: Vec<AdminFence>,
    pub rgeo_fences: Vec<RgeoFence>,
    pub poi_fences: Vec<PoiFence>,
    pub poi_tok_fences: Vec<StrFence>,
    pub st_tok_fences: Vec<StrFence>,
}

impl ShardRoot {
    pub fn encode(&self, data_base: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(65_536);
        write_str(&mut out, &self.shard_id);
        out.extend_from_slice(&deg_to_e7(self.min_lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.min_lon).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.max_lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.max_lon).to_le_bytes());

        write_uvarint(
            &mut out,
            self.admin_names_block.offset.saturating_sub(data_base),
        );
        write_uvarint(&mut out, self.admin_names_block.comp_len as u64);
        write_uvarint(&mut out, self.admin_names_block.raw_len as u64);

        write_uvarint(&mut out, self.macro_poly_fences.len() as u64);
        let mut prev_idx = 0u32;
        let mut cursor = data_base as i64;
        for mp in &self.macro_poly_fences {
            write_uvarint(&mut out, (mp.first_admin_idx - prev_idx) as u64);
            write_uvarint(&mut out, (mp.last_admin_idx - mp.first_admin_idx) as u64);
            out.extend_from_slice(&deg_to_e7(mp.min_lat).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(mp.min_lon).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(mp.max_lat).to_le_bytes());
            out.extend_from_slice(&deg_to_e7(mp.max_lon).to_le_bytes());
            write_svarint(&mut out, mp.block.offset as i64 - cursor);
            write_uvarint(&mut out, mp.block.comp_len as u64);
            write_uvarint(&mut out, mp.block.raw_len as u64);
            prev_idx = mp.first_admin_idx;
            cursor = mp.block.offset as i64 + mp.block.comp_len as i64;
        }

        encode_str_fences(&mut out, &self.attr_fences, data_base);

        write_uvarint(&mut out, self.ent_fences.len() as u64);
        let mut prev_hid = 0u32;
        let mut prev_cell = 0u64;
        let mut cursor = data_base as i64;
        for ef in &self.ent_fences {
            write_uvarint(&mut out, (ef.first_hilbert_id - prev_hid) as u64);
            write_uvarint(&mut out, ef.first_s2_cell.wrapping_sub(prev_cell));
            write_uvarint(&mut out, ef.last_s2_cell.wrapping_sub(ef.first_s2_cell));
            write_svarint(&mut out, ef.block.offset as i64 - cursor);
            write_uvarint(&mut out, ef.block.comp_len as u64);
            write_uvarint(&mut out, ef.block.raw_len as u64);
            prev_hid = ef.first_hilbert_id;
            prev_cell = ef.first_s2_cell;
            cursor = ef.block.offset as i64 + ef.block.comp_len as i64;
        }

        write_uvarint(&mut out, self.addr_fences.len() as u64);
        let mut prev_sid = 0u32;
        let mut cursor = data_base as i64;
        for af in &self.addr_fences {
            write_uvarint(&mut out, (af.first_street_id - prev_sid) as u64);
            write_uvarint(&mut out, af.first_hn_key);
            write_svarint(&mut out, af.block.offset as i64 - cursor);
            write_uvarint(&mut out, af.block.comp_len as u64);
            write_uvarint(&mut out, af.block.raw_len as u64);
            prev_sid = af.first_street_id;
            cursor = af.block.offset as i64 + af.block.comp_len as i64;
        }

        encode_s2_fences(
            &mut out,
            &self.admin_fences,
            data_base,
            |f| (f.first_s2_cell, f.last_s2_cell, f.block),
        );
        encode_s2_fences(
            &mut out,
            &self.rgeo_fences,
            data_base,
            |f| (f.first_s2_cell, f.last_s2_cell, f.block),
        );
        encode_s2_fences(
            &mut out,
            &self.poi_fences,
            data_base,
            |f| (f.first_s2_cell, f.last_s2_cell, f.block),
        );
        encode_str_fences(&mut out, &self.poi_tok_fences, data_base);
        encode_str_fences(&mut out, &self.st_tok_fences, data_base);
        out
    }

    pub fn decode(raw: &[u8], compression: Compression, data_base: u64) -> Result<Self> {
        let mut r = BinReader::new(raw);
        let shard_id = r.read_str()?;
        let min_lat = e7_to_deg(r.read_i32()?);
        let min_lon = e7_to_deg(r.read_i32()?);
        let max_lat = e7_to_deg(r.read_i32()?);
        let max_lon = e7_to_deg(r.read_i32()?);

        let an_off = r.read_uvarint()?;
        let an_comp = r.read_uvarint()? as u32;
        let an_raw = r.read_uvarint()? as u32;
        let admin_names_block = BlockRef {
            offset: if an_comp == 0 { 0 } else { data_base + an_off },
            comp_len: an_comp,
            raw_len: an_raw,
        };

        let n_mp = r.read_uvarint()? as usize;
        let mut macro_poly_fences = Vec::with_capacity(n_mp);
        let mut prev_idx = 0u32;
        let mut cursor = data_base as i64;
        for _ in 0..n_mp {
            let first_admin_idx = prev_idx + r.read_uvarint()? as u32;
            let last_admin_idx = first_admin_idx + r.read_uvarint()? as u32;
            let b_min_lat = e7_to_deg(r.read_i32()?);
            let b_min_lon = e7_to_deg(r.read_i32()?);
            let b_max_lat = e7_to_deg(r.read_i32()?);
            let b_max_lon = e7_to_deg(r.read_i32()?);
            let off = (cursor + r.read_svarint()?) as u64;
            let comp_len = r.read_uvarint()? as u32;
            let raw_len = r.read_uvarint()? as u32;
            prev_idx = first_admin_idx;
            cursor = off as i64 + comp_len as i64;
            macro_poly_fences.push(MacroPolyFence {
                first_admin_idx,
                last_admin_idx,
                min_lat: b_min_lat,
                min_lon: b_min_lon,
                max_lat: b_max_lat,
                max_lon: b_max_lon,
                block: BlockRef {
                    offset: off,
                    comp_len,
                    raw_len,
                },
            });
        }

        let attr_fences = decode_str_fences(&mut r, data_base)?;

        let n_ent = r.read_uvarint()? as usize;
        let mut ent_fences = Vec::with_capacity(n_ent);
        let mut prev_hid = 0u32;
        let mut prev_cell = 0u64;
        let mut cursor = data_base as i64;
        for _ in 0..n_ent {
            let hid = prev_hid + r.read_uvarint()? as u32;
            let first_cell = prev_cell.wrapping_add(r.read_uvarint()?);
            let last_cell = first_cell.wrapping_add(r.read_uvarint()?);
            let off = (cursor + r.read_svarint()?) as u64;
            let comp_len = r.read_uvarint()? as u32;
            let raw_len = r.read_uvarint()? as u32;
            prev_hid = hid;
            prev_cell = first_cell;
            cursor = off as i64 + comp_len as i64;
            ent_fences.push(EntFence {
                first_hilbert_id: hid,
                first_s2_cell: first_cell,
                last_s2_cell: last_cell,
                block: BlockRef {
                    offset: off,
                    comp_len,
                    raw_len,
                },
            });
        }

        let n_addr = r.read_uvarint()? as usize;
        let mut addr_fences = Vec::with_capacity(n_addr);
        let mut prev_sid = 0u32;
        let mut cursor = data_base as i64;
        for _ in 0..n_addr {
            let sid = prev_sid + r.read_uvarint()? as u32;
            let hn_key = r.read_uvarint()?;
            let off = (cursor + r.read_svarint()?) as u64;
            let comp_len = r.read_uvarint()? as u32;
            let raw_len = r.read_uvarint()? as u32;
            prev_sid = sid;
            cursor = off as i64 + comp_len as i64;
            addr_fences.push(AddrFence {
                first_street_id: sid,
                first_hn_key: hn_key,
                block: BlockRef {
                    offset: off,
                    comp_len,
                    raw_len,
                },
            });
        }

        let admin_fences = decode_s2_fences(&mut r, data_base, |first, last, block| AdminFence {
            first_s2_cell: first,
            last_s2_cell: last,
            block,
        })?;
        let rgeo_fences = decode_s2_fences(&mut r, data_base, |first, last, block| RgeoFence {
            first_s2_cell: first,
            last_s2_cell: last,
            block,
        })?;
        let poi_fences = decode_s2_fences(&mut r, data_base, |first, last, block| PoiFence {
            first_s2_cell: first,
            last_s2_cell: last,
            block,
        })?;
        let poi_tok_fences = if r.remaining() > 0 {
            decode_str_fences(&mut r, data_base)?
        } else {
            Vec::new()
        };
        let st_tok_fences = if r.remaining() > 0 {
            decode_str_fences(&mut r, data_base)?
        } else {
            Vec::new()
        };

        Ok(Self {
            version: TXG_VERSION,
            compression,
            shard_id,
            min_lat,
            min_lon,
            max_lat,
            max_lon,
            admin_names_block,
            macro_poly_fences,
            attr_fences,
            ent_fences,
            addr_fences,
            admin_fences,
            rgeo_fences,
            poi_fences,
            poi_tok_fences,
            st_tok_fences,
        })
    }

    /// O(log B) lookup of the `POI_TOK` inverted-index block containing `token`.
    pub fn find_poi_tok_block(&self, token: &str) -> Option<&StrFence> {
        find_str_fence(&self.poi_tok_fences, token)
    }

    /// O(log B) lookup of the `ST_TOK` street distinctive-token inverted-index block containing `token`.
    pub fn find_st_tok_block(&self, token: &str) -> Option<&StrFence> {
        find_str_fence(&self.st_tok_fences, token)
    }

    /// O(log B) lookup of the exact 24 KiB `MACRO_POLY` block containing `admin_idx`.
    pub fn find_macro_poly_by_idx(&self, admin_idx: u32) -> Option<MacroPolyFence> {
        let idx = self
            .macro_poly_fences
            .partition_point(|f| f.first_admin_idx <= admin_idx);
        if idx == 0 {
            return None;
        }
        let f = self.macro_poly_fences[idx - 1];
        (admin_idx <= f.last_admin_idx).then_some(f)
    }

    /// Filter `MACRO_POLY` blocks whose union bbox covers `(lat, lon)` for lazy reverse PIP.
    pub fn find_macro_polys_for_point(&self, lat: f64, lon: f64, limit: usize) -> Vec<MacroPolyFence> {
        let mut out = Vec::new();
        for &f in &self.macro_poly_fences {
            if lat >= f.min_lat && lat <= f.max_lat && lon >= f.min_lon && lon <= f.max_lon {
                out.push(f);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn find_poi_blocks_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<PoiFence> {
        find_s2_fences_in_range(&self.poi_fences, min_cell, max_cell, limit, |f| {
            (f.first_s2_cell, f.last_s2_cell)
        })
    }

    pub fn find_rgeo_tiles_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<RgeoFence> {
        find_s2_fences_in_range(&self.rgeo_fences, min_cell, max_cell, limit, |f| {
            (f.first_s2_cell, f.last_s2_cell)
        })
    }

    pub fn find_ent_block_by_id(&self, hilbert_id: u32) -> Option<EntFence> {
        let idx = self
            .ent_fences
            .partition_point(|f| f.first_hilbert_id <= hilbert_id);
        if idx == 0 {
            None
        } else {
            Some(self.ent_fences[idx - 1])
        }
    }

    pub fn find_ent_blocks_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<EntFence> {
        find_s2_fences_in_range(&self.ent_fences, min_cell, max_cell, limit, |f| {
            (f.first_s2_cell, f.last_s2_cell)
        })
    }

    pub fn find_admin_blocks_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<AdminFence> {
        find_s2_fences_in_range(&self.admin_fences, min_cell, max_cell, limit, |f| {
            (f.first_s2_cell, f.last_s2_cell)
        })
    }

    pub fn find_addr_blocks(
        &self,
        street_id: u32,
        hn_key: Option<u64>,
        max_blocks: usize,
    ) -> Vec<AddrFence> {
        if self.addr_fences.is_empty() {
            return Vec::new();
        }
        let target_key = hn_key.unwrap_or(0);
        let idx = self
            .addr_fences
            .partition_point(|f| (f.first_street_id, f.first_hn_key) <= (street_id, target_key));
        let mut start = idx.saturating_sub(1);
        // When `max_blocks >= 3` on a targeted `hn_key` lookup, also include the preceding block
        // of the same street (`idx - 2`) so lower-bracket interpolation works cleanly across
        // block boundaries (e.g. target HN is near the start of block `idx - 1` or only exists in
        // a conflicting postcode inside block `idx - 1` while the lower anchor sits at the end of
        // block `idx - 2`).
        if max_blocks >= 3
            && hn_key.is_some()
            && idx >= 2
            && self.addr_fences[idx - 1].first_street_id == street_id
            && self.addr_fences[idx - 2].first_street_id == street_id
        {
            start = idx - 2;
        }
        let mut out = Vec::new();
        if hn_key.is_none() {
            // Unbounded street scan (postcode-snapping long boulevards & street intersections):
            // collect all blocks touching `street_id` and evenly stride-sample across the full
            // road length so outer postcodes on multi-block avenues are never truncated!
            let mut all_fences = Vec::new();
            for f in &self.addr_fences[start..] {
                if f.first_street_id > street_id {
                    break;
                }
                all_fences.push(*f);
            }
            if all_fences.len() <= max_blocks || max_blocks <= 1 {
                all_fences.truncate(max_blocks);
                return all_fences;
            }
            let n = all_fences.len();
            for i in 0..max_blocks {
                let pick = (i * (n - 1)) / (max_blocks - 1);
                out.push(all_fences[pick]);
            }
            return out;
        }
        for f in &self.addr_fences[start..] {
            if out.len() >= max_blocks {
                break;
            }
            if f.first_street_id > street_id {
                break;
            }
            out.push(*f);
            if let Some(hk) = hn_key {
                if f.first_street_id == street_id && f.first_hn_key > hk && out.len() >= 2 {
                    break;
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Core Record Types (`AttrRow`, `TxgEntity`, `TxgAddr`, `TxgAdmin`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct SpilledPostPageRef {
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub page: BlockRef,
    pub sub_idx: u16,
}

#[derive(Clone, Debug)]
pub enum AttrPostings {
    Inline(Vec<(u64, u32)>),
    SpilledPages(Vec<SpilledPostPageRef>),
}

#[derive(Clone, Debug)]
pub struct AttrRow {
    pub norm: String,
    pub idf_q8: u8,
    pub entity_count: u32,
    pub footprint: S2Footprint,
    pub postings: AttrPostings,
}

impl AttrRow {
    /// Shard-size-invariant inverse document frequency derived from `entity_count`.
    /// Using a fixed global reference corpus constant eliminates the 100x+ shard-size
    /// skew (`us_dc` 22k vs `br_se` 3.2M) when ranking candidates across 128 planetary shards.
    #[inline]
    pub fn idf(&self) -> f64 {
        const GLOBAL_REF_ENTS: f64 = 450_000.0;
        ((GLOBAL_REF_ENTS + 1.0) / (self.entity_count.max(1) as f64 + 1.0))
            .ln()
            .max(0.5)
    }
}

pub const ENT_FLAG_HAS_ADDRS: u8 = 0x01;
pub const ENT_FLAG_HAS_POLYLINE: u8 = 0x02;
pub const ENT_FLAG_SAME_PARENTS: u8 = 0x04;

#[derive(Clone, Debug)]
pub struct TxgEntity {
    pub hilbert_id: u32,
    pub s2_cell: u64,
    pub layer: u8,
    pub source: u8,
    pub pop_q8: u8,
    pub flags: u8,
    pub lat: f64,
    pub lon: f64,
    pub name: String,
    pub polyline: Vec<(f64, f64)>,
    pub polyline_breaks: Vec<u16>,
    /// Precomputed 5-slot full-resolution PIP parent indices into `ADMIN_NAMES` / `MACRO_POLY`:
    /// `[country_idx, region_idx, county_idx, locality_idx, sublocality_idx]` (`NO_ADMIN` if none).
    pub parent_admins: [u32; 5],
    /// TXS4 pack-time POI category bitmask (`POI_CAT_*`, populated in `POIS` blocks).
    pub category_bits: u16,
}

impl TxgEntity {
    #[inline]
    pub fn popularity(&self) -> f64 {
        (self.pop_q8 as f64) / 255.0
    }

    pub fn polyline_segments(&self) -> impl Iterator<Item = &[(f64, f64)]> {
        struct SegIter<'a> {
            pts: &'a [(f64, f64)],
            breaks: &'a [u16],
            idx: usize,
            start: usize,
            done_single: bool,
        }
        impl<'a> Iterator for SegIter<'a> {
            type Item = &'a [(f64, f64)];
            fn next(&mut self) -> Option<Self::Item> {
                if self.pts.is_empty() {
                    return None;
                }
                if self.breaks.is_empty() {
                    if self.done_single {
                        return None;
                    }
                    self.done_single = true;
                    return Some(self.pts);
                }
                while self.idx < self.breaks.len() {
                    let end = (self.breaks[self.idx] as usize).min(self.pts.len());
                    self.idx += 1;
                    let s = self.start;
                    self.start = end;
                    if end > s {
                        return Some(&self.pts[s..end]);
                    }
                }
                None
            }
        }
        SegIter {
            pts: &self.polyline,
            breaks: &self.polyline_breaks,
            idx: 0,
            start: 0,
            done_single: false,
        }
    }
}

pub const ADDR_FLAG_IS_PARCEL: u8 = 0x01;
pub const ADDR_FLAG_CUSTOM_LOCALITY: u8 = 0x02;
pub const ADDR_FLAG_HAS_RANGE: u8 = 0x04;
/// Street-block address-range interpolation endpoint (e.g. US Census TIGER/Line `ADDRFEAT`):
/// never returned as an exact `rooftop`, excluded from `RGEO` reverse tiles, and used strictly
/// for bracketed/endpoint interpolation when no real rooftop exists!
pub const ADDR_FLAG_RANGE_ANCHOR: u8 = 0x08;

#[derive(Clone, Debug)]
pub struct TxgAddr {
    pub street_hilbert_id: u32,
    pub hn_key: u64,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub is_parcel: bool,
    pub is_range_anchor: bool,
    pub apn: String,
    pub locality_override: u32,
    /// Optional upper house number for multi-number cadastral parcel ranges (`0` = single number).
    pub to_hn: u32,
}

#[derive(Clone, Debug)]
pub struct TxgAdmin {
    pub s2_cell: u64,
    pub layer: u8,
    pub pop_q8: u8,
    pub lat: f64,
    pub lon: f64,
    pub name: String,
    pub geometry: Option<Geometry<f64>>,
}

impl TxgAdmin {
    #[inline]
    pub fn popularity(&self) -> f64 {
        (self.pop_q8 as f64) / 255.0
    }
}

pub fn encode_admin_block(rows: &[TxgAdmin], max_rings: usize, max_pts_per_ring: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 64);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev_cell = 0u64;
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    for (i, a) in rows.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&a.s2_cell.to_le_bytes());
        } else {
            write_uvarint(&mut out, a.s2_cell.wrapping_sub(prev_cell));
        }
        out.push(a.layer);
        out.push(a.pop_q8);
        let la = deg_to_e7(a.lat) as i64;
        let lo = deg_to_e7(a.lon) as i64;
        write_svarint(&mut out, la - prev_la);
        write_svarint(&mut out, lo - prev_lo);
        write_str(&mut out, &a.name);
        let (rings_lim, pts_lim) = if a.layer >= 3 {
            (max_rings.min(2), max_pts_per_ring.min(28))
        } else {
            (max_rings, max_pts_per_ring)
        };
        write_compact_polygon_rings(&mut out, a.geometry.as_ref(), rings_lim, pts_lim);
        prev_cell = a.s2_cell;
        prev_la = la;
        prev_lo = lo;
    }
    out
}

pub fn decode_admin_block(raw: &[u8]) -> Result<Vec<TxgAdmin>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev_cell = 0u64;
    let mut la = 0i64;
    let mut lo = 0i64;
    for i in 0..n {
        let cell = if i == 0 {
            r.read_u64()?
        } else {
            prev_cell.wrapping_add(r.read_uvarint()?)
        };
        let layer = r.read_u8()?;
        let pop_q8 = r.read_u8()?;
        la += r.read_svarint()?;
        lo += r.read_svarint()?;
        let name = r.read_str()?;
        let geometry = read_compact_polygon(&mut r)?;
        prev_cell = cell;
        out.push(TxgAdmin {
            s2_cell: cell,
            layer,
            pop_q8,
            lat: e7_to_deg(la as i32),
            lon: e7_to_deg(lo as i32),
            name,
            geometry,
        });
    }
    Ok(out)
}

fn encode_s2_fences<T>(
    out: &mut Vec<u8>,
    fences: &[T],
    data_base: u64,
    fields: impl Fn(&T) -> (u64, u64, BlockRef),
) {
    write_uvarint(out, fences.len() as u64);
    let mut prev_cell = 0u64;
    let mut cursor = data_base as i64;
    for f in fences {
        let (first, last, block) = fields(f);
        write_uvarint(out, first.wrapping_sub(prev_cell));
        write_uvarint(out, last.wrapping_sub(first));
        write_svarint(out, block.offset as i64 - cursor);
        write_uvarint(out, block.comp_len as u64);
        write_uvarint(out, block.raw_len as u64);
        prev_cell = first;
        cursor = block.offset as i64 + block.comp_len as i64;
    }
}

fn decode_s2_fences<T>(
    r: &mut BinReader<'_>,
    data_base: u64,
    build: impl Fn(u64, u64, BlockRef) -> T,
) -> Result<Vec<T>> {
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev_cell = 0u64;
    let mut cursor = data_base as i64;
    for _ in 0..n {
        let first = prev_cell.wrapping_add(r.read_uvarint()?);
        let last = first.wrapping_add(r.read_uvarint()?);
        let off = (cursor + r.read_svarint()?) as u64;
        let comp_len = r.read_uvarint()? as u32;
        let raw_len = r.read_uvarint()? as u32;
        prev_cell = first;
        cursor = off as i64 + comp_len as i64;
        out.push(build(
            first,
            last,
            BlockRef {
                offset: off,
                comp_len,
                raw_len,
            },
        ));
    }
    Ok(out)
}

fn find_s2_fences_in_range<T: Copy>(
    fences: &[T],
    min_cell: u64,
    max_cell: u64,
    limit: usize,
    bounds: impl Fn(&T) -> (u64, u64),
) -> Vec<T> {
    if fences.is_empty() {
        return Vec::new();
    }
    let start = fences.partition_point(|f| bounds(f).1 < min_cell);
    let mut out = Vec::new();
    for f in &fences[start..] {
        if bounds(f).0 > max_cell || out.len() >= limit {
            break;
        }
        out.push(*f);
    }
    out
}
