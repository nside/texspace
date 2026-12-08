//! Router archive writer (`TXGR\x04` — `router.txg`).

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;

use crate::codec::{Compression, HEADER_SIZE, TXG_VERSION, compress_block};
use crate::format::{
    AttrShardRow, RouterAdminRow, RouterHeader, RouterRoot, ShardCatalogEntry, StrFence,
};
use crate::v4::{
    ShardSet, TrigramRow, encode_attr_shard_block, encode_router_admin_block, encode_trigram_block,
    extract_trigrams,
};

use super::{now_unix, pack_chunked_blocks, write_archive_atomic};

const ROUTER_ATTR_BLOCK_TARGET_RAW: usize = 96 * 1024;
const ROUTER_ADMIN_BLOCK_TARGET_RAW: usize = 56 * 1024;
const ROUTER_HOT_PLACE_BLOCK_TARGET_RAW: usize = 32 * 1024;
const ROUTER_TRIGRAM_BLOCK_TARGET_RAW: usize = 48 * 1024;
const ROUTER_BOOT_TOP_ADMINS_MAX: usize = 4_000;
const ROUTER_TRIGRAM_MAX_ENTRIES: usize = 48;

#[derive(Clone, Debug)]
pub struct RouterWriteStats {
    pub file_bytes: u64,
    pub root_comp_bytes: u64,
    pub root_raw_bytes: u64,
    pub attr_blocks: usize,
    pub admin_blocks: usize,
    pub hot_place_blocks: usize,
    pub trigram_blocks: usize,
    pub total_attrs: u64,
    pub total_admins: u64,
}

fn populate_attr_top_shards(attrs: &mut [AttrShardRow], admins: &[RouterAdminRow]) {
    let mut admin_prom_map: HashMap<&str, Vec<(u16, u8, u8)>> = HashMap::new();
    for a in admins {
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
    for row in attrs {
        if row.shard_set.is_empty() && row.shard_mask != 0 {
            row.shard_set = ShardSet::from_mask(row.shard_mask);
        }
        if !row.top_shards.is_empty() || row.shard_set.len() <= 1 {
            continue;
        }
        let Some(cands) = admin_prom_map.get(row.attr_norm.as_str()) else {
            continue;
        };
        let mut filtered: Vec<(u16, u8, u8)> = cands
            .iter()
            .copied()
            .filter(|&(sid, _, _)| row.shard_set.contains(sid))
            .collect();
        if filtered.is_empty() {
            continue;
        }
        filtered.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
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

fn build_postal_prefixes(attrs: &[AttrShardRow]) -> Vec<(String, Vec<u16>)> {
    let mut pref_shards: HashMap<String, Vec<u16>> = HashMap::new();
    for row in attrs {
        let s = row.attr_norm.as_str();
        let is_postal_key = (s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit()))
            || ((5..=7).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_alphanumeric())
                && s.bytes().any(|b| b.is_ascii_digit())
                && s.bytes().any(|b| b.is_ascii_alphabetic()));
        if !is_postal_key || s.len() < 3 {
            continue;
        }
        let entry = pref_shards.entry(s[..3].to_string()).or_default();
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
    let mut postal_prefixes: Vec<(String, Vec<u16>)> = pref_shards
        .into_iter()
        .filter_map(|(k, mut sids)| {
            sids.sort_unstable();
            (!sids.is_empty() && sids.len() <= 3).then_some((k, sids))
        })
        .collect();
    postal_prefixes.sort_by(|a, b| a.0.cmp(&b.0));
    postal_prefixes
}

fn build_boot_admins(admins: &[RouterAdminRow]) -> Vec<RouterAdminRow> {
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
    boot_admins
}

/// Popularity-tiered `hot_places` deduplicated per `(name_norm, shard_idx)` so 4/6/8-char
/// unfocused autocomplete never starves on dense prefixes like `"san "` or `"new "`.
fn build_hot_places(admins: &[RouterAdminRow]) -> Vec<RouterAdminRow> {
    let mut hot_best: HashMap<(&str, u16), usize> = HashMap::new();
    for (idx, a) in admins.iter().enumerate() {
        let is_hot = (a.layer <= 1
            || (a.layer == 2 && a.pop_q8 >= 165)
            || (a.layer == 3 && a.pop_q8 >= 175)
            || (matches!(a.layer, 4..=6) && a.pop_q8 >= 180)
            || (a.layer == 8 && a.pop_q8 >= 170)
            || (a.layer == 10 && a.pop_q8 >= 188))
            && (a.layer <= 6 || a.display_name != a.name_norm || !a.display_name.is_ascii());
        if !is_hot || a.name_norm.len() < 2 {
            continue;
        }
        hot_best
            .entry((a.name_norm.as_str(), a.shard_idx))
            .and_modify(|prev_idx| {
                let prev = &admins[*prev_idx];
                if a.pop_q8 > prev.pop_q8 || (a.pop_q8 == prev.pop_q8 && a.layer < prev.layer) {
                    *prev_idx = idx;
                }
            })
            .or_insert(idx);
    }
    let mut hot_places: Vec<RouterAdminRow> =
        hot_best.into_values().map(|i| admins[i].clone()).collect();
    hot_places.sort_by(|a, b| {
        a.name_norm
            .cmp(&b.name_norm)
            .then_with(|| b.pop_q8.cmp(&a.pop_q8))
            .then_with(|| a.layer.cmp(&b.layer))
    });
    hot_places
}

fn build_trigram_rows(hot_places: &[RouterAdminRow]) -> Vec<TrigramRow> {
    let mut tg_map: HashMap<String, Vec<(u16, u8, String)>> = HashMap::new();
    for a in hot_places {
        let is_tg_prom = a.layer <= 1
            || (a.layer == 2 && a.pop_q8 >= 175)
            || (a.layer == 3 && a.pop_q8 >= 178)
            || (a.layer == 8 && a.pop_q8 >= 175)
            || (a.layer == 10 && a.pop_q8 >= 192);
        if !is_tg_prom || a.name_norm.chars().count() < 4 || a.name_norm.len() > 48 {
            continue;
        }
        for tg in extract_trigrams(&a.name_norm) {
            tg_map
                .entry(tg)
                .or_default()
                .push((a.shard_idx, a.pop_q8, a.name_norm.clone()));
        }
    }
    let mut trigram_rows: Vec<TrigramRow> = tg_map
        .into_iter()
        .map(|(trigram, mut entries)| {
            entries.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| a.2.cmp(&b.2))
                    .then_with(|| a.0.cmp(&b.0))
            });
            entries.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
            entries.truncate(ROUTER_TRIGRAM_MAX_ENTRIES);
            TrigramRow { trigram, entries }
        })
        .collect();
    trigram_rows.sort_by(|a, b| a.trigram.cmp(&b.trigram));
    trigram_rows
}

/// Write a pure TXG v4 router (`TXGR\x04`) with:
/// - Variable `u16` `ShardSet` + inline top-3 `(shard_id, pop_q8)` prominence hints per `AttrShardRow`
/// - Boot-resident `top_admins` (top 4,000 global countries/regions/cities for 0-RTT routing)
/// - Boot-resident `postal_prefixes` (unambiguous 3-char postal prefix -> shard map for 0-RTT routing)
/// - Popularity-tiered `hot_place_fences` (~200k-300k prominent places for 1-RTT unfocused 4/6/8c autocomplete)
/// - Lazy global `trigram_fences` (0 bytes on normal queries; 1-RTT char-0/1 typo recovery globally)
pub fn write_router_txg(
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

    populate_attr_top_shards(&mut attrs, &admins);
    let postal_prefixes = build_postal_prefixes(&attrs);
    let boot_admins = build_boot_admins(&admins);
    let hot_places = build_hot_places(&admins);
    let trigram_rows = build_trigram_rows(&hot_places);

    let mut data_buf: Vec<u8> = Vec::with_capacity(4 * 1024 * 1024);
    let est_admin = |a: &RouterAdminRow| a.name_norm.len().min(14) + a.display_name.len().min(20) + 15;

    let attr_fences_rel = pack_chunked_blocks(
        &attrs,
        ROUTER_ATTR_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |r| r.attr_norm.len().min(12) + r.shard_set.len().min(8) * 2 + r.top_shards.len() * 3 + 8,
        |sl, _, _| encode_attr_shard_block(sl),
        |sl, _, _, block| StrFence {
            first_key: sl[0].attr_norm.clone(),
            block,
        },
    )?;
    let admin_fences_rel = pack_chunked_blocks(
        &admins,
        ROUTER_ADMIN_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        est_admin,
        |sl, _, _| encode_router_admin_block(sl),
        |sl, _, _, block| StrFence {
            first_key: sl[0].name_norm.clone(),
            block,
        },
    )?;
    let hot_place_fences_rel = pack_chunked_blocks(
        &hot_places,
        ROUTER_HOT_PLACE_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        est_admin,
        |sl, _, _| encode_router_admin_block(sl),
        |sl, _, _, block| StrFence {
            first_key: sl[0].name_norm.clone(),
            block,
        },
    )?;
    let trigram_fences_rel = pack_chunked_blocks(
        &trigram_rows,
        ROUTER_TRIGRAM_BLOCK_TARGET_RAW,
        compression,
        &mut data_buf,
        |r| {
            let row_est: usize = r.entries.iter().map(|(_, _, s)| s.len() + 5).sum();
            r.trigram.len() + row_est + 6
        },
        |sl, _, _| encode_trigram_block(sl),
        |sl, _, _, block| StrFence {
            first_key: sl[0].trigram.clone(),
            block,
        },
    )?;

    let attr_blocks = attr_fences_rel.len();
    let admin_blocks = admin_fences_rel.len();
    let hot_place_blocks = hot_place_fences_rel.len();
    let trigram_blocks = trigram_fences_rel.len();

    let root = RouterRoot {
        version: TXG_VERSION,
        compression,
        shards: shards.clone(),
        attr_fences: attr_fences_rel,
        admin_fences: admin_fences_rel,
        hot_place_fences: hot_place_fences_rel,
        trigram_fences: trigram_fences_rel,
        postal_prefixes,
        top_admins: boot_admins,
    };
    let root_raw = root.encode(0);
    let root_raw_len = root_raw.len() as u64;
    let root_comp = compress_block(&root_raw, compression)?;

    let header = RouterHeader {
        version: TXG_VERSION,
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
    write_archive_atomic(out_path, &header.to_bytes(), &root_comp, &data_buf)?;

    Ok(RouterWriteStats {
        file_bytes: HEADER_SIZE as u64 + root_comp.len() as u64 + data_buf.len() as u64,
        root_comp_bytes: root_comp.len() as u64,
        root_raw_bytes: root_raw_len,
        attr_blocks,
        admin_blocks,
        hot_place_blocks,
        trigram_blocks,
        total_attrs: attrs.len() as u64,
        total_admins: admins.len() as u64,
    })
}
