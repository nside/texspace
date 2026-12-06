//! Structured records and block encoders/decoders for TXG v1 archives (`TXGR` & `TXGS`).

use anyhow::{Result, bail};
use geo::Geometry;
use serde::{Deserialize, Serialize};
use texspace_spatial::S2Footprint;

use crate::codec::*;
use crate::v3::{PoiFence, RgeoFence, ShardSet};

// ---------------------------------------------------------------------------
// 64-byte Archive Headers (Supports BOTH TXG v2 and TXG v3!)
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
        let magic = if self.version >= 3 { MAGIC_ROUTER_V3 } else { MAGIC_ROUTER };
        buf[0..8].copy_from_slice(&magic);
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
        let version = if buf[0..8] == MAGIC_ROUTER {
            2
        } else if buf[0..8] == MAGIC_ROUTER_V3 {
            3
        } else {
            bail!("invalid TXGR magic header");
        };
        Ok(Self {
            version,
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
        let magic = if self.version >= 3 { MAGIC_SHARD_V3 } else { MAGIC_SHARD };
        buf[0..8].copy_from_slice(&magic);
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
        let version = if buf[0..8] == MAGIC_SHARD {
            2
        } else if buf[0..8] == MAGIC_SHARD_V3 {
            3
        } else {
            bail!("invalid TXGS magic header");
        };
        Ok(Self {
            version,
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
// Router Root & Leaf Blocks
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
    /// Exact byte count `HEADER_SIZE + root_comp_len` so clients fetch header+root in 1 Range.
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
    /// TXR3 boot-resident postal prefix table (sorted by prefix, e.g. US 3-digit / UK outward / CA FSA).
    pub postal_prefixes: Vec<(String, Vec<u16>)>,
    /// TXR3 boot-resident top global countries/regions/cities (sorted by `name_norm`) for 0-extra-RTT routing.
    pub top_admins: Vec<RouterAdminRow>,
}

impl RouterRoot {
    pub fn encode(&self, data_base_offset: u64) -> Vec<u8> {
        self.encode_versioned(self.version.max(2), data_base_offset)
    }

    pub fn encode_versioned(&self, version: u8, data_base_offset: u64) -> Vec<u8> {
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
        if version >= 3 {
            // Postal prefixes (front-coded).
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
            // Boot top-admins block (reuses compact v3 router admin encoder!).
            let ta_raw = crate::v3::encode_router_admin_block_v3(&self.top_admins);
            write_uvarint(&mut out, ta_raw.len() as u64);
            out.extend_from_slice(&ta_raw);
        }
        out
    }

    pub fn decode(raw: &[u8], compression: Compression, data_base_offset: u64) -> Result<Self> {
        Self::decode_versioned(raw, 2, compression, data_base_offset)
    }

    pub fn decode_versioned(
        raw: &[u8],
        version: u8,
        compression: Compression,
        data_base_offset: u64,
    ) -> Result<Self> {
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
        let (postal_prefixes, top_admins) = if version >= 3 && r.remaining() > 0 {
            let np = r.read_uvarint()? as usize;
            let mut prefs = Vec::with_capacity(np);
            let mut prev = String::new();
            for _ in 0..np {
                let p = r.read_front_coded(&prev)?;
                let ns = r.read_uvarint()? as usize;
                let mut sids = Vec::with_capacity(ns);
                for _ in 0..ns {
                    sids.push(r.read_u16()?);
                }
                prev = p.clone();
                prefs.push((p, sids));
            }
            let ta_len = r.read_uvarint()? as usize;
            let ta_bytes = r.read_exact(ta_len)?;
            let tas = crate::v3::decode_router_admin_block_v3(ta_bytes)?;
            (prefs, tas)
        } else {
            (Vec::new(), Vec::new())
        };
        Ok(Self {
            version,
            compression,
            shards,
            attr_fences,
            admin_fences,
            postal_prefixes,
            top_admins,
        })
    }

    /// Fast boot-resident lookup of top global countries/regions/cities (`0` extra RTTs in TXR3!).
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

    /// Fast boot-resident postal prefix lookup (`0` extra RTTs in TXR3!).
    pub fn find_postal_prefix(&self, prefix: &str) -> Option<&[u16]> {
        self.postal_prefixes
            .binary_search_by(|(p, _)| p.as_str().cmp(prefix))
            .ok()
            .map(|idx| self.postal_prefixes[idx].1.as_slice())
    }

    /// Find the single `attr_fences` block that could contain `key` (or `None` if `< first_key`).
    pub fn find_attr_block(&self, key: &str) -> Option<&StrFence> {
        find_str_fence(&self.attr_fences, key)
    }

    /// Find all `admin_fences` blocks that could contain keys starting with `prefix`.
    pub fn find_admin_prefix_blocks(&self, prefix: &str, max_blocks: usize) -> Vec<&StrFence> {
        find_str_prefix_fences(&self.admin_fences, prefix, max_blocks)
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
    /// TXR3 inline top-3 `(shard_id, pop_q8)` prominence hints (eliminates 15–20 ADMIN fetches/query!).
    pub top_shards: Vec<(u16, u8)>,
}

pub fn encode_attr_shard_block(rows: &[AttrShardRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 14);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.attr_norm);
        let pop = row.shard_mask.count_ones();
        if (1..=8).contains(&pop) {
            out.push(pop as u8);
            let mut m = row.shard_mask;
            while m != 0 {
                let bit = m.trailing_zeros() as u8;
                out.push(bit);
                m &= m - 1;
            }
        } else {
            out.push(0xFF);
            out.extend_from_slice(&row.shard_mask.to_le_bytes());
        }
        prev = &row.attr_norm;
    }
    out
}

pub fn decode_attr_shard_block(raw: &[u8]) -> Result<Vec<AttrShardRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let key = r.read_front_coded(&prev)?;
        let tag = r.read_u8()?;
        let mask = if tag == 0xFF {
            r.read_u128()?
        } else {
            let mut m = 0u128;
            for _ in 0..tag {
                let bit = r.read_u8()?;
                if bit < 128 {
                    m |= 1u128 << bit;
                }
            }
            m
        };
        prev = key.clone();
        out.push(AttrShardRow {
            attr_norm: key,
            shard_mask: mask,
            shard_set: ShardSet::from_u128(mask),
            top_shards: Vec::new(),
        });
    }
    Ok(out)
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

pub fn encode_router_admin_block(rows: &[RouterAdminRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 24);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.name_norm);
        if row.display_name == row.name_norm {
            write_str(&mut out, "");
        } else {
            write_str(&mut out, &row.display_name);
        }
        out.push(row.layer);
        out.push(row.pop_q8);
        out.push(row.shard_idx.min(255) as u8);
        out.extend_from_slice(&deg_to_e7(row.lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(row.lon).to_le_bytes());
        prev = &row.name_norm;
    }
    out
}

pub fn decode_router_admin_block(raw: &[u8]) -> Result<Vec<RouterAdminRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let name_norm = r.read_front_coded(&prev)?;
        let disp = r.read_str()?;
        let display_name = if disp.is_empty() { name_norm.clone() } else { disp };
        let layer = r.read_u8()?;
        let pop_q8 = r.read_u8()?;
        let shard_idx = r.read_u8()? as u16;
        let lat = e7_to_deg(r.read_i32()?);
        let lon = e7_to_deg(r.read_i32()?);
        prev = name_norm.clone();
        out.push(RouterAdminRow {
            name_norm,
            display_name,
            layer,
            pop_q8,
            shard_idx,
            lat,
            lon,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Shard Root & Leaf Blocks
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct PostBlockMeta {
    pub first_s2_cell: u64,
    pub last_s2_cell: u64,
    pub block: BlockRef,
}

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
    /// Full `ADMIN_MACRO` (coords + polygons; fetched lazily in TXS3!).
    pub macro_admin_block: BlockRef,
    /// TXS3 contiguous `ADMIN_NAMES` block immediately following `ShardRoot` (loaded in 0..64 KiB boot!).
    pub admin_names_block: BlockRef,
    pub attr_fences: Vec<StrFence>,
    /// Populated in TXS2; empty in TXS3 (replaced by bucketed `SpilledPages` in `ATTR`).
    pub post_blocks: Vec<PostBlockMeta>,
    pub ent_fences: Vec<EntFence>,
    pub addr_fences: Vec<AddrFence>,
    pub admin_fences: Vec<AdminFence>,
    /// TXS3 Hilbert `RGEO` spatial reverse tiles for 1-RTT rooftop/street reverse geocoding.
    pub rgeo_fences: Vec<RgeoFence>,
    /// Optional TXS3 Hilbert `POIS` blocks (`LAYER_CAMPUS | LAYER_LANDMARK | LAYER_VENUE` only)
    /// for 20-30x denser serverless nearby search, focused autocomplete, and Section 5.5 POI expansion.
    pub poi_fences: Vec<PoiFence>,
}

impl ShardRoot {
    pub fn encode(&self, data_base: u64) -> Vec<u8> {
        self.encode_versioned(self.version.max(2), data_base)
    }

    pub fn encode_versioned(&self, version: u8, data_base: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(65_536);
        write_str(&mut out, &self.shard_id);
        out.extend_from_slice(&deg_to_e7(self.min_lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.min_lon).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.max_lat).to_le_bytes());
        out.extend_from_slice(&deg_to_e7(self.max_lon).to_le_bytes());
        write_uvarint(
            &mut out,
            self.macro_admin_block.offset.saturating_sub(data_base),
        );
        write_uvarint(&mut out, self.macro_admin_block.comp_len as u64);
        write_uvarint(&mut out, self.macro_admin_block.raw_len as u64);

        encode_str_fences(&mut out, &self.attr_fences, data_base);

        write_uvarint(&mut out, self.post_blocks.len() as u64);
        let mut cursor = data_base as i64;
        for pb in &self.post_blocks {
            out.extend_from_slice(&pb.first_s2_cell.to_le_bytes());
            out.extend_from_slice(&pb.last_s2_cell.to_le_bytes());
            write_svarint(&mut out, pb.block.offset as i64 - cursor);
            write_uvarint(&mut out, pb.block.comp_len as u64);
            write_uvarint(&mut out, pb.block.raw_len as u64);
            cursor = pb.block.offset as i64 + pb.block.comp_len as i64;
        }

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

        write_uvarint(&mut out, self.admin_fences.len() as u64);
        let mut prev_cell = 0u64;
        let mut cursor = data_base as i64;
        for ad in &self.admin_fences {
            write_uvarint(&mut out, ad.first_s2_cell.wrapping_sub(prev_cell));
            write_uvarint(&mut out, ad.last_s2_cell.wrapping_sub(ad.first_s2_cell));
            write_svarint(&mut out, ad.block.offset as i64 - cursor);
            write_uvarint(&mut out, ad.block.comp_len as u64);
            write_uvarint(&mut out, ad.block.raw_len as u64);
            prev_cell = ad.first_s2_cell;
            cursor = ad.block.offset as i64 + ad.block.comp_len as i64;
        }

        if version >= 3 {
            write_uvarint(
                &mut out,
                self.admin_names_block.offset.saturating_sub(data_base),
            );
            write_uvarint(&mut out, self.admin_names_block.comp_len as u64);
            write_uvarint(&mut out, self.admin_names_block.raw_len as u64);

            write_uvarint(&mut out, self.rgeo_fences.len() as u64);
            let mut prev_cell = 0u64;
            let mut cursor = data_base as i64;
            for rg in &self.rgeo_fences {
                write_uvarint(&mut out, rg.first_s2_cell.wrapping_sub(prev_cell));
                write_uvarint(&mut out, rg.last_s2_cell.wrapping_sub(rg.first_s2_cell));
                write_svarint(&mut out, rg.block.offset as i64 - cursor);
                write_uvarint(&mut out, rg.block.comp_len as u64);
                write_uvarint(&mut out, rg.block.raw_len as u64);
                prev_cell = rg.first_s2_cell;
                cursor = rg.block.offset as i64 + rg.block.comp_len as i64;
            }

            if !self.poi_fences.is_empty() {
                write_uvarint(&mut out, self.poi_fences.len() as u64);
                let mut prev_cell = 0u64;
                let mut cursor = data_base as i64;
                for pf in &self.poi_fences {
                    write_uvarint(&mut out, pf.first_s2_cell.wrapping_sub(prev_cell));
                    write_uvarint(&mut out, pf.last_s2_cell.wrapping_sub(pf.first_s2_cell));
                    write_svarint(&mut out, pf.block.offset as i64 - cursor);
                    write_uvarint(&mut out, pf.block.comp_len as u64);
                    write_uvarint(&mut out, pf.block.raw_len as u64);
                    prev_cell = pf.first_s2_cell;
                    cursor = pf.block.offset as i64 + pf.block.comp_len as i64;
                }
            }
        }
        out
    }

    pub fn decode(raw: &[u8], compression: Compression, data_base: u64) -> Result<Self> {
        Self::decode_versioned(raw, 2, compression, data_base)
    }

    pub fn decode_versioned(
        raw: &[u8],
        version: u8,
        compression: Compression,
        data_base: u64,
    ) -> Result<Self> {
        let mut r = BinReader::new(raw);
        let shard_id = r.read_str()?;
        let min_lat = e7_to_deg(r.read_i32()?);
        let min_lon = e7_to_deg(r.read_i32()?);
        let max_lat = e7_to_deg(r.read_i32()?);
        let max_lon = e7_to_deg(r.read_i32()?);
        let macro_admin_block = BlockRef {
            offset: data_base + r.read_uvarint()?,
            comp_len: r.read_uvarint()? as u32,
            raw_len: r.read_uvarint()? as u32,
        };

        let attr_fences = decode_str_fences(&mut r, data_base)?;

        let n_post = r.read_uvarint()? as usize;
        let mut post_blocks = Vec::with_capacity(n_post);
        let mut cursor = data_base as i64;
        for _ in 0..n_post {
            let first_s2_cell = r.read_u64()?;
            let last_s2_cell = r.read_u64()?;
            let off = (cursor + r.read_svarint()?) as u64;
            let comp_len = r.read_uvarint()? as u32;
            let raw_len = r.read_uvarint()? as u32;
            cursor = off as i64 + comp_len as i64;
            post_blocks.push(PostBlockMeta {
                first_s2_cell,
                last_s2_cell,
                block: BlockRef {
                    offset: off,
                    comp_len,
                    raw_len,
                },
            });
        }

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

        let n_admin = r.read_uvarint()? as usize;
        let mut admin_fences = Vec::with_capacity(n_admin);
        let mut prev_cell = 0u64;
        let mut cursor = data_base as i64;
        for _ in 0..n_admin {
            let first_cell = prev_cell.wrapping_add(r.read_uvarint()?);
            let last_cell = first_cell.wrapping_add(r.read_uvarint()?);
            let off = (cursor + r.read_svarint()?) as u64;
            let comp_len = r.read_uvarint()? as u32;
            let raw_len = r.read_uvarint()? as u32;
            prev_cell = first_cell;
            cursor = off as i64 + comp_len as i64;
            admin_fences.push(AdminFence {
                first_s2_cell: first_cell,
                last_s2_cell: last_cell,
                block: BlockRef {
                    offset: off,
                    comp_len,
                    raw_len,
                },
            });
        }

        let (admin_names_block, rgeo_fences, poi_fences) = if version >= 3 && r.remaining() > 0 {
            let an_off = r.read_uvarint()?;
            let an_comp = r.read_uvarint()? as u32;
            let an_raw = r.read_uvarint()? as u32;
            let an_blk = BlockRef {
                offset: if an_comp == 0 { 0 } else { data_base + an_off },
                comp_len: an_comp,
                raw_len: an_raw,
            };
            let n_rgeo = r.read_uvarint()? as usize;
            let mut rgeos = Vec::with_capacity(n_rgeo);
            let mut prev_cell = 0u64;
            let mut cursor = data_base as i64;
            for _ in 0..n_rgeo {
                let first_cell = prev_cell.wrapping_add(r.read_uvarint()?);
                let last_cell = first_cell.wrapping_add(r.read_uvarint()?);
                let off = (cursor + r.read_svarint()?) as u64;
                let comp_len = r.read_uvarint()? as u32;
                let raw_len = r.read_uvarint()? as u32;
                prev_cell = first_cell;
                cursor = off as i64 + comp_len as i64;
                rgeos.push(RgeoFence {
                    first_s2_cell: first_cell,
                    last_s2_cell: last_cell,
                    block: BlockRef {
                        offset: off,
                        comp_len,
                        raw_len,
                    },
                });
            }
            let pois = if r.remaining() > 0 {
                let n_poi = r.read_uvarint()? as usize;
                let mut out_p = Vec::with_capacity(n_poi);
                let mut prev_cell = 0u64;
                let mut cursor = data_base as i64;
                for _ in 0..n_poi {
                    let first_cell = prev_cell.wrapping_add(r.read_uvarint()?);
                    let last_cell = first_cell.wrapping_add(r.read_uvarint()?);
                    let off = (cursor + r.read_svarint()?) as u64;
                    let comp_len = r.read_uvarint()? as u32;
                    let raw_len = r.read_uvarint()? as u32;
                    prev_cell = first_cell;
                    cursor = off as i64 + comp_len as i64;
                    out_p.push(PoiFence {
                        first_s2_cell: first_cell,
                        last_s2_cell: last_cell,
                        block: BlockRef {
                            offset: off,
                            comp_len,
                            raw_len,
                        },
                    });
                }
                out_p
            } else {
                Vec::new()
            };
            (an_blk, rgeos, pois)
        } else {
            (BlockRef::default(), Vec::new(), Vec::new())
        };

        Ok(Self {
            version,
            compression,
            shard_id,
            min_lat,
            min_lon,
            max_lat,
            max_lon,
            macro_admin_block,
            admin_names_block,
            attr_fences,
            post_blocks,
            ent_fences,
            addr_fences,
            admin_fences,
            rgeo_fences,
            poi_fences,
        })
    }

    pub fn find_poi_blocks_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<PoiFence> {
        if self.poi_fences.is_empty() {
            return Vec::new();
        }
        let start = self.poi_fences.partition_point(|f| f.last_s2_cell < min_cell);
        let mut out = Vec::new();
        for f in &self.poi_fences[start..] {
            if f.first_s2_cell > max_cell || out.len() >= limit {
                break;
            }
            out.push(*f);
        }
        out
    }

    pub fn find_rgeo_tiles_for_s2_range(
        &self,
        min_cell: u64,
        max_cell: u64,
        limit: usize,
    ) -> Vec<RgeoFence> {
        if self.rgeo_fences.is_empty() {
            return Vec::new();
        }
        let start = self.rgeo_fences.partition_point(|f| f.last_s2_cell < min_cell);
        let mut out = Vec::new();
        for f in &self.rgeo_fences[start..] {
            if f.first_s2_cell > max_cell || out.len() >= limit {
                break;
            }
            out.push(*f);
        }
        out
    }

    pub fn find_ent_block_by_id(&self, hilbert_id: u32) -> Option<EntFence> {
        let idx = self.ent_fences.partition_point(|f| f.first_hilbert_id <= hilbert_id);
        if idx == 0 {
            None
        } else {
            Some(self.ent_fences[idx - 1])
        }
    }

    pub fn find_ent_blocks_for_s2_range(&self, min_cell: u64, max_cell: u64, limit: usize) -> Vec<EntFence> {
        if self.ent_fences.is_empty() {
            return Vec::new();
        }
        let start = self
            .ent_fences
            .partition_point(|f| f.last_s2_cell < min_cell);
        let mut out = Vec::new();
        for f in &self.ent_fences[start..] {
            if f.first_s2_cell > max_cell || out.len() >= limit {
                break;
            }
            out.push(*f);
        }
        out
    }

    pub fn find_admin_blocks_for_s2_range(&self, min_cell: u64, max_cell: u64, limit: usize) -> Vec<AdminFence> {
        if self.admin_fences.is_empty() {
            return Vec::new();
        }
        let start = self
            .admin_fences
            .partition_point(|f| f.last_s2_cell < min_cell);
        let mut out = Vec::new();
        for f in &self.admin_fences[start..] {
            if f.first_s2_cell > max_cell || out.len() >= limit {
                break;
            }
            out.push(*f);
        }
        out
    }

    /// Find all `ADDR` blocks overlapping `(street_id, hn_key)` (or the entire street when `hn_key` is None).
    pub fn find_addr_blocks(&self, street_id: u32, hn_key: Option<u64>, max_blocks: usize) -> Vec<AddrFence> {
        if self.addr_fences.is_empty() {
            return Vec::new();
        }
        let target_key = hn_key.unwrap_or(0);
        let idx = self
            .addr_fences
            .partition_point(|f| (f.first_street_id, f.first_hn_key) <= (street_id, target_key));
        let start = idx.saturating_sub(1);
        let mut out = Vec::new();
        for f in &self.addr_fences[start..] {
            if out.len() >= max_blocks {
                break;
            }
            if f.first_street_id > street_id {
                break;
            }
            out.push(*f);
            if let Some(hk) = hn_key {
                // Keep at most the block containing `hk` plus 1 neighbor for interpolation bracketing.
                if f.first_street_id == street_id && f.first_hn_key > hk && out.len() >= 2 {
                    break;
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Section 1 & 2: ATTR & POST Blocks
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
    Spilled { first_block: u32, block_count: u16 },
    /// TXS3 direct bucketed `POST` page refs (ZERO `POST_dir` entries in `ShardRoot`!).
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
    #[inline]
    pub fn idf(&self) -> f64 {
        (self.idf_q8 as f64) / 10.0
    }
}

pub fn encode_attr_block(rows: &[AttrRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 48);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev = "";
    for row in rows {
        write_front_coded(&mut out, prev, &row.norm);
        out.push(row.idf_q8);
        write_uvarint(&mut out, row.entity_count as u64);
        let cells = row.footprint.cells();
        write_uvarint(&mut out, cells.len() as u64);
        let mut prev_c = 0u64;
        for (i, &c) in cells.iter().enumerate() {
            if i == 0 {
                out.extend_from_slice(&c.to_le_bytes());
            } else {
                write_uvarint(&mut out, c.wrapping_sub(prev_c));
            }
            prev_c = c;
        }
        match &row.postings {
            AttrPostings::Inline(pairs) => {
                out.push(0);
                write_uvarint(&mut out, pairs.len() as u64);
                let mut pc = 0u64;
                for (i, &(c, hid)) in pairs.iter().enumerate() {
                    if i == 0 {
                        out.extend_from_slice(&c.to_le_bytes());
                    } else {
                        write_uvarint(&mut out, c.wrapping_sub(pc));
                    }
                    write_uvarint(&mut out, hid as u64);
                    pc = c;
                }
            }
            AttrPostings::Spilled {
                first_block,
                block_count,
            } => {
                out.push(1);
                write_uvarint(&mut out, *first_block as u64);
                write_uvarint(&mut out, *block_count as u64);
            }
            AttrPostings::SpilledPages(pages) => {
                out.push(2);
                write_uvarint(&mut out, pages.len() as u64);
                for p in pages {
                    out.extend_from_slice(&p.first_s2_cell.to_le_bytes());
                    out.extend_from_slice(&p.last_s2_cell.to_le_bytes());
                    write_uvarint(&mut out, p.page.offset);
                    write_uvarint(&mut out, p.page.comp_len as u64);
                    write_uvarint(&mut out, p.page.raw_len as u64);
                    write_uvarint(&mut out, p.sub_idx as u64);
                }
            }
        }
        prev = &row.norm;
    }
    out
}

pub fn decode_attr_block(raw: &[u8]) -> Result<Vec<AttrRow>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev = String::new();
    for _ in 0..n {
        let norm = r.read_front_coded(&prev)?;
        let idf_q8 = r.read_u8()?;
        let entity_count = r.read_uvarint()? as u32;
        let n_cells = r.read_uvarint()? as usize;
        let mut cells = Vec::with_capacity(n_cells);
        let mut prev_c = 0u64;
        for i in 0..n_cells {
            let c = if i == 0 {
                r.read_u64()?
            } else {
                prev_c.wrapping_add(r.read_uvarint()?)
            };
            cells.push(c);
            prev_c = c;
        }
        let mode = r.read_u8()?;
        let postings = if mode == 0 {
            let np = r.read_uvarint()? as usize;
            let mut pairs = Vec::with_capacity(np);
            let mut pc = 0u64;
            for i in 0..np {
                let c = if i == 0 {
                    r.read_u64()?
                } else {
                    pc.wrapping_add(r.read_uvarint()?)
                };
                let hid = r.read_uvarint()? as u32;
                pairs.push((c, hid));
                pc = c;
            }
            AttrPostings::Inline(pairs)
        } else {
            let first_block = r.read_uvarint()? as u32;
            let block_count = r.read_uvarint()? as u16;
            AttrPostings::Spilled {
                first_block,
                block_count,
            }
        };
        prev = norm.clone();
        out.push(AttrRow {
            norm,
            idf_q8,
            entity_count,
            footprint: S2Footprint::from_normalized(cells),
            postings,
        });
    }
    Ok(out)
}

pub fn encode_post_block(pairs: &[(u64, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pairs.len() * 10);
    write_uvarint(&mut out, pairs.len() as u64);
    let mut pc = 0u64;
    for (i, &(c, hid)) in pairs.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&c.to_le_bytes());
        } else {
            write_uvarint(&mut out, c.wrapping_sub(pc));
        }
        write_uvarint(&mut out, hid as u64);
        pc = c;
    }
    out
}

pub fn decode_post_block(raw: &[u8]) -> Result<Vec<(u64, u32)>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut pc = 0u64;
    for i in 0..n {
        let c = if i == 0 {
            r.read_u64()?
        } else {
            pc.wrapping_add(r.read_uvarint()?)
        };
        let hid = r.read_uvarint()? as u32;
        out.push((c, hid));
        pc = c;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Section 3: ENTS Blocks (Hilbert-sorted Entities)
// ---------------------------------------------------------------------------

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
    /// TXS3 multi-segment end offsets into `polyline` (empty for single-segment / TXS2).
    pub polyline_breaks: Vec<u16>,
    /// Precomputed full-resolution PIP parent indices into `ADMIN_MACRO` / `ADMIN_NAMES`:
    /// `[country_idx, region_idx, county_idx, locality_idx]` (`NO_ADMIN` if none).
    pub parent_admins: [u32; 4],
}

impl TxgEntity {
    #[inline]
    pub fn popularity(&self) -> f64 {
        (self.pop_q8 as f64) / 255.0
    }

    /// Iterate over individual polyline segments (1 segment for LineString/TXS2, up to 8 for MultiLineString/TXS3).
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

pub fn encode_ent_block(rows: &[TxgEntity], raw_geoms: &[Option<&Geometry<f64>>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len() * 48);
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev_cell = 0u64;
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    let mut prev_parents = [NO_ADMIN; 4];
    for (i, e) in rows.iter().enumerate() {
        if i == 0 {
            out.extend_from_slice(&e.s2_cell.to_le_bytes());
        } else {
            write_uvarint(&mut out, e.s2_cell.wrapping_sub(prev_cell));
        }
        out.push(e.layer);
        out.push(e.source);
        out.push(e.pop_q8);
        let has_line = raw_geoms
            .get(i)
            .and_then(|g| *g)
            .is_some_and(|g| matches!(g, Geometry::LineString(_) | Geometry::MultiLineString(_)))
            || !e.polyline.is_empty();
        let same_parents = i > 0 && e.parent_admins == prev_parents;
        let mut flags = e.flags & ENT_FLAG_HAS_ADDRS;
        if has_line {
            flags |= ENT_FLAG_HAS_POLYLINE;
        }
        if same_parents {
            flags |= ENT_FLAG_SAME_PARENTS;
        }
        out.push(flags);
        let la = deg_to_e7(e.lat) as i64;
        let lo = deg_to_e7(e.lon) as i64;
        write_svarint(&mut out, la - prev_la);
        write_svarint(&mut out, lo - prev_lo);
        write_str(&mut out, &e.name);
        if !same_parents {
            let mut pmask = 0u8;
            for (slot, &idx) in e.parent_admins.iter().enumerate() {
                if idx != NO_ADMIN {
                    pmask |= 1u8 << slot;
                }
            }
            out.push(pmask);
            for &idx in &e.parent_admins {
                if idx != NO_ADMIN {
                    write_uvarint(&mut out, idx as u64);
                }
            }
            prev_parents = e.parent_admins;
        }
        if flags & ENT_FLAG_HAS_POLYLINE != 0 {
            if let Some(Some(g)) = raw_geoms.get(i) {
                write_compact_polyline(&mut out, g, 24);
            } else {
                write_uvarint(&mut out, e.polyline.len() as u64);
                let mut pla = 0i64;
                let mut plo = 0i64;
                for &(lat, lon) in &e.polyline {
                    let vla = deg_to_e7(lat) as i64;
                    let vlo = deg_to_e7(lon) as i64;
                    write_svarint(&mut out, vla - pla);
                    write_svarint(&mut out, vlo - plo);
                    pla = vla;
                    plo = vlo;
                }
            }
        }
        prev_cell = e.s2_cell;
        prev_la = la;
        prev_lo = lo;
    }
    out
}

pub fn decode_ent_block(raw: &[u8], first_hilbert_id: u32) -> Result<Vec<TxgEntity>> {
    let mut r = BinReader::new(raw);
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut prev_cell = 0u64;
    let mut la = 0i64;
    let mut lo = 0i64;
    let mut prev_parents = [NO_ADMIN; 4];
    for i in 0..n {
        let cell = if i == 0 {
            r.read_u64()?
        } else {
            prev_cell.wrapping_add(r.read_uvarint()?)
        };
        let layer = r.read_u8()?;
        let source = r.read_u8()?;
        let pop_q8 = r.read_u8()?;
        let flags = r.read_u8()?;
        la += r.read_svarint()?;
        lo += r.read_svarint()?;
        let name = r.read_str()?;
        let parent_admins = if flags & ENT_FLAG_SAME_PARENTS != 0 {
            prev_parents
        } else {
            let pmask = r.read_u8()?;
            let mut p = [NO_ADMIN; 4];
            for (slot, item) in p.iter_mut().enumerate() {
                if (pmask & (1u8 << slot)) != 0 {
                    *item = r.read_uvarint()? as u32;
                }
            }
            prev_parents = p;
            p
        };
        let polyline = if flags & ENT_FLAG_HAS_POLYLINE != 0 {
            read_compact_polyline(&mut r)?
        } else {
            Vec::new()
        };
        prev_cell = cell;
        out.push(TxgEntity {
            hilbert_id: first_hilbert_id + i as u32,
            s2_cell: cell,
            layer,
            source,
            pop_q8,
            flags,
            lat: e7_to_deg(la as i32),
            lon: e7_to_deg(lo as i32),
            name,
            polyline,
            polyline_breaks: Vec::new(),
            parent_admins,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Section 4: ADDR Blocks (Rooftop + Parcel Addresses)
// ---------------------------------------------------------------------------

pub const ADDR_FLAG_IS_PARCEL: u8 = 0x01;
pub const ADDR_FLAG_CUSTOM_LOCALITY: u8 = 0x02;

#[derive(Clone, Debug)]
pub struct TxgAddr {
    pub street_hilbert_id: u32,
    pub hn_key: u64,
    pub housenumber: String,
    pub lat: f64,
    pub lon: f64,
    pub postcode: String,
    pub is_parcel: bool,
    pub apn: String,
    /// Full-resolution PIP locality index into `ADMIN_MACRO` when this rooftop sits in a different
    /// locality than its parent street's `parent_admins[3]` (`NO_ADMIN` = inherit street's parents).
    pub locality_override: u32,
}

pub fn encode_addr_block(rows: &[TxgAddr]) -> Vec<u8> {
    let mut pc_dict: Vec<&str> = Vec::new();
    let mut pc_map: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for r in rows {
        if !r.postcode.is_empty() && !pc_map.contains_key(r.postcode.as_str()) {
            let idx = pc_dict.len() + 1;
            pc_dict.push(r.postcode.as_str());
            pc_map.insert(r.postcode.as_str(), idx);
        }
    }
    let mut out = Vec::with_capacity(rows.len() * 14);
    write_uvarint(&mut out, pc_dict.len() as u64);
    for pc in &pc_dict {
        write_str(&mut out, pc);
    }
    write_uvarint(&mut out, rows.len() as u64);
    let mut prev_sid = 0u32;
    let mut prev_la = 0i64;
    let mut prev_lo = 0i64;
    for r in rows {
        write_uvarint(&mut out, (r.street_hilbert_id - prev_sid) as u64);
        write_str(&mut out, &r.housenumber);
        let la = deg_to_e7(r.lat) as i64;
        let lo = deg_to_e7(r.lon) as i64;
        write_svarint(&mut out, la - prev_la);
        write_svarint(&mut out, lo - prev_lo);
        let pc_idx = if r.postcode.is_empty() {
            0
        } else {
            *pc_map.get(r.postcode.as_str()).unwrap_or(&0)
        };
        write_uvarint(&mut out, pc_idx as u64);
        let mut kind = 0u8;
        if r.is_parcel {
            kind |= ADDR_FLAG_IS_PARCEL;
        }
        if r.locality_override != NO_ADMIN {
            kind |= ADDR_FLAG_CUSTOM_LOCALITY;
        }
        out.push(kind);
        if r.is_parcel {
            write_str(&mut out, &r.apn);
        }
        if r.locality_override != NO_ADMIN {
            write_uvarint(&mut out, r.locality_override as u64);
        }
        prev_sid = r.street_hilbert_id;
        prev_la = la;
        prev_lo = lo;
    }
    out
}

pub fn decode_addr_block(raw: &[u8]) -> Result<Vec<TxgAddr>> {
    let mut r = BinReader::new(raw);
    let n_pc = r.read_uvarint()? as usize;
    let mut pc_dict = Vec::with_capacity(n_pc);
    for _ in 0..n_pc {
        pc_dict.push(r.read_str()?);
    }
    let n = r.read_uvarint()? as usize;
    let mut out = Vec::with_capacity(n);
    let mut sid = 0u32;
    let mut la = 0i64;
    let mut lo = 0i64;
    for _ in 0..n {
        sid += r.read_uvarint()? as u32;
        let housenumber = r.read_str()?;
        la += r.read_svarint()?;
        lo += r.read_svarint()?;
        let pc_idx = r.read_uvarint()? as usize;
        let postcode = if pc_idx == 0 || pc_idx > pc_dict.len() {
            String::new()
        } else {
            pc_dict[pc_idx - 1].clone()
        };
        let kind = r.read_u8()?;
        let (is_parcel, apn) = if kind & ADDR_FLAG_IS_PARCEL != 0 {
            (true, r.read_str()?)
        } else {
            (false, String::new())
        };
        let locality_override = if kind & ADDR_FLAG_CUSTOM_LOCALITY != 0 {
            r.read_uvarint()? as u32
        } else {
            NO_ADMIN
        };
        let hn_key = hn_sort_key(&housenumber);
        out.push(TxgAddr {
            street_hilbert_id: sid,
            hn_key,
            housenumber,
            lat: e7_to_deg(la as i32),
            lon: e7_to_deg(lo as i32),
            postcode,
            is_parcel,
            apn,
            locality_override,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Section 5: ADMIN & ADMIN_MACRO Blocks (Boundary-Respecting Polygons)
// ---------------------------------------------------------------------------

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
        // Keep macro Country/Region/County boundaries high-fidelity; simplify fine Locality/suburb
        // rings slightly more so shard `ADMIN_MACRO` blocks stay compact over HTTP Range.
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
